# A command queue between the stack's processes

> **Historical record.** This proposal is implemented (phase B, 2026-12-17)
> and no longer maintained. The current design is in
> [design.md](design.md), [hal.md](hal.md) and the method tables in
> [rpc-methods.md](rpc-methods.md); where they differ, they win.

Status: **signed off by the user** (decisions in section 15). This
document describes the stack as it will be after phase B. Phase A is
merged; phase B follows section 13. It changes shared contracts
(`chibio-api`; `chibio-rpc`, which becomes `chibio-manager`; design.md
§2, §3, §5, §7, §9; hal.md); WP10 carries it into those documents.

The method tables (ids, classes, kinds, deadlines, callers, types) are
in [rpc-methods.md](rpc-methods.md). Its phase B tables are the
contract; this document names methods only where the design needs them.

Related:
* `docs/rpc-redesign.txt`: the draft this document works out.
* [proposal-data-collector.md](proposal-data-collector.md) (below: the
  **collector proposal**) specifies the datalogger. This document wins
  where they differ.
* `docs/measurements/process-priorities.md` on the branch
  `proposal-realtime-threads` (below: the **priorities report**). Its
  option 2, a synchronous control path without tokio, is what the command
  queue does for every link inside the stack.

## 1. Summary

* **Inside the stack** (HAL, reactors, supervisor, datalogger, manager)
  the processes talk through a **command queue** (`chibio-cq`): Unix
  sockets of type `SOCK_SEQPACKET`, one message per request, reply or
  one-way message, a fixed header and a MessagePack body, at most 4 KiB.
  Every message type is bounded below that by construction (4.2).
  No tokio, no JSON, no blocking pool and no tarpc on these paths.
* **No thread is created to answer a command.** Each listener has one
  dispatcher thread. It checks each request's deadline and answers it at
  once, hands it to a thread that already exists (in the HAL: an
  executor, `hal-maint`, `hal-safety`, the event hub) or queues it on a
  fixed lane thread. Any thread can send the reply. Nothing blocks in the
  dispatcher.
* **Sends never block.** At the queue's level a full socket buffer
  (`EAGAIN`) is an error: on a request the caller gets `Unavailable`; on
  a reply or a stream item the server closes the connection. A
  data-stream thread loses that send and closes its connection; its
  next send reconnects and sends its full state, the one blocking send,
  on its own connection (5.1). The buffers are sized so that this doesn't happen in
  normal operation.
* **One connection per calling thread**, made lazily and local to the
  thread, also for the data stream to the datalogger: no lock and no
  receiver thread.
* **One job per process:**
  - the **HAL** drives the hardware;
  - each **reactor** runs one reactor's scripts and links no SQLite: it
    gets everything it needs from the manager;
  - the **datalogger** (`chibio-datalogger`) takes the data stream (the
    reactors' state, checkpoints and events, the supervisor's system
    state), numbers and timestamps what it receives, commits it to
    SQLite, history included, and serves one live subscription. It offers
    no queries to others;
  - the **manager** (`chibio-manager`) does all other database work and
    the experiment lifecycle, joins and resumes the reactors, and is the
    only backend of the outside clients;
  - the **supervisor** only starts, stops and watches the processes,
    tells the manager when a reactor process starts or ends, publishes
    the system state and keeps the clock trust. It knows nothing about
    experiments.
* **Outside the stack** (`chibio-web`, `chibioctl`, tools) everything goes
  through the manager over tarpc and JSON. Live data comes as a long poll,
  `watch_next`. The web and `chibioctl` link neither SQLite nor the
  command queue.
* **One declaration per service.** The `chibio-api` traits are the
  interface. The `service!` macro in `chibio-cq` generates the wire layer
  from one method list; thin hand-written adapters implement the traits
  on top.
* **Crashes are handled, not optimised.** A process restart (datalogger,
  reactor, manager, supervisor) should never happen in practice. Every
  process recovers from one, but some loss after a crash is accepted
  where avoiding it would cost complexity: crash-only paths get the
  simplest handling that keeps the data consistent.

## 2. Background and measurements

**The starting point.** Before phase A every link was tarpc 0.38 with a
JSON codec over Unix sockets (design.md §3). Each process had a 2-worker
tokio runtime and ran every handler on tokio's blocking pool. A
`set_outputs` from a reactor crossed three to four threads on each side.
On the device:

| Call | Round trip on the device |
|---|---|
| empty call | 1.6 ms |
| `status` | 3.8 ms |
| 4 callers on one connection | about 790 calls/s |

RPC threads took about half of the stack's CPU (priorities report §8.2),
most of it for the web's per-second polls of every reactor. Phase A
removed that polling.

**Host measurements** (x86 desktop, several cores). The empty tarpc call
took 43 µs there against 1.6 ms on the device (37×). That factor comes
from thread hand-offs on several cores against one, so it doesn't carry
over to codec CPU or to a socket round trip. The device spike V0 (phase
A, 13) measures these on the device; its numbers aren't copied into this
document yet, so every device figure below is marked as an estimate.

* **Transport.** A blocking round trip of a 64-byte request and a 32-byte
  reply over a connected `SOCK_SEQPACKET` pair: **9.4 µs median, 11.3 µs
  p99**. The socket round trip itself costs two context switches; the
  rest of tarpc's 43 µs is hand-offs.
* **Codecs** on real `chibio-api` types:

  | Message | JSON | MessagePack (named fields) | CBOR | postcard / bitcode / MessagePack as arrays |
  |---|---|---|---|---|
  | `set_outputs` args (3 levels) | 145 B, enc 0.40 µs, dec 0.62 µs | 129 B, 0.46 / 0.40 µs | 112 B, 0.45 / 0.99 µs | postcard 59 B, 0.29 / 0.20 µs |
  | a snapshot of 60 variables | 17.4 KB, 26 / 150 µs | 14.0 KB, 22 / 124 µs | 13.0 KB, 21 / 165 µs | **fail** |
  | 23 records × 9 values | 9.9 KB, 15 / 188 µs | 7.7 KB, 12 / 168 µs | 7.7 KB, 10 / 200 µs | **fail** |
  | 1000 records | 443 KB, 0.65 / 8.0 ms | 335 KB, 0.50 / 7.2 ms | 336 KB, 0.42 / 9.0 ms | **fail** |

  - **Positional formats can't encode the types.** They use internally
    tagged enums (about 20), `#[serde(flatten)]`, an untagged `Value`,
    `serde_json::Value` fields and `skip_serializing_if`. These need a
    self-describing format, and they define the HTTP API's JSON, so they
    stay.
  - **The codec isn't the cost.** A control message encodes and decodes
    in about 2 µs on the host in any format. For bulk data the format
    changes decoding by 10–20 %; not sending the data saves 100 %.
  - **JSON loses float precision.** 12 % of 100 000 floats came back
    different in the last bit (serde_json's `float_roundtrip` is off).
    MessagePack is exact.
* **Socket limits** (default send buffer 212 992 B on the host; on the
  device an estimated 163 840 B, V0's number replaces it):
  - 26 messages of 4 KiB queued before `EAGAIN`; a send never wrote part
    of a message;
  - a 300 KB message failed at once with `EMSGSIZE`;
  - `net.unix.max_dgram_qlen` (10) doesn't apply to a connected pair;
  - the kernel puts at most about 64 KiB of a unix datagram into page
    fragments; the rest needs one contiguous allocation.

## 3. Processes

### 3.1 Overview

```
  outside the stack
  ─────────────────
  browser ── HTTP ──► chibio-web ──┐
                                   ├── tarpc/JSON ──► chibio-manager ── metadata, reads ──► experiment.sqlite
  chibioctl ───────────────────────┘                        │
  ───────────────────────────── command queue (cq) ─────────┼─────────────────────────────────────────
  inside the stack                                          ├─ join, resume, run, stop; commands ──► chibio-reactor ×N
                                                            ├─ presence ping; rescan, time, … ─────► chibio-supervisor
                                                            ├─ flush, open/close_experiment; listen ► chibio-datalogger
                                                            └─ forwarded commands ─────────────────► chibio-hal

  chibio-supervisor ── presence notices (one-way) ──► chibio-manager
                    ── system state (one-way) ──► chibio-datalogger
                    ── ping, health (liveness) ──► reactors, HAL, datalogger, manager
  chibio-reactor ── hardware ops ──► chibio-hal
                 ── values, events, checkpoints ──► chibio-datalogger ── history, events, state ──► experiment.sqlite
```

| Caller | Callee | Over | For |
|---|---|---|---|
| reactor | HAL | cq | the `Reactor` operations of its device; `hal_info`; `wait_events` |
| reactor | datalogger | cq | `event`, `value`, `checkpoint`, all one-way, one connection per sending thread |
| supervisor | HAL | cq | `health` (liveness and the `hal/…` keys), `scan`, `devices`, `force_release`, `reset_*` |
| supervisor | reactors | cq | `ping` |
| supervisor | datalogger | cq | `health` (liveness); `value`, `event` (one-way, one connection per sending thread) |
| supervisor | manager | cq | presence notices (one-way); `ping` (liveness) |
| manager | supervisor | cq | `presence_ping` (one-way); `time_status` (6.4); the outside clients' calls, forwarded on demand |
| manager | reactors | cq | `join`, `resume`, `run`, `stop`, `lifecycle_state`; forwarded commands |
| manager | HAL | cq | forwarded commands |
| manager | datalogger | cq | `flush`, `open_experiment`, `close_experiment`; `listen` (its one subscriber) |
| manager | databases | SQLite | experiment metadata (writes), history, records, scripts, export, `query` |
| datalogger | databases | SQLite | records (events and history rows), `sample_values` and the `state` table (writes) |
| web, chibioctl | manager | tarpc/JSON | everything |

**Nobody inside the stack waits on the manager.** The supervisor's
presence notices are one-way and never block it.

### 3.2 What each process owns

| Process | Job | SQLite | tokio | Rhai | Real time |
|---|---|---|---|---|---|
| `chibio-hal` | the hardware: executors, leases, safety, watchdog | no | no | no | yes |
| `chibio-reactor` ×N | one reactor's scripts, variables, adapters, manual control | no | no | yes | yes |
| `chibio-supervisor` | start, stop and watch the processes; presence notices; system state; clock trust | no | no | no | yes |
| `chibio-datalogger` | the data stream: events, values, checkpoints, system state (memory only), commits, the subscription | writes | no | no | no |
| `chibio-manager` | experiments and the database, joins and resumes, the outside clients' only backend | reads and writes | yes | yes (`chibio-script`) | no |
| `chibio-web` | UI, only through the manager; its own systemd unit | no | yes | no | no |
| `chibioctl` | command line, only through the manager (offline mode: 9.2) | no | yes | no | no |

No real-time process links tokio or SQLite. The supervisor is what a
monitoring process that must not fail needs: no SQLite, no Rhai, no
experiment state.

### 3.3 The watchdog

The watchdog is the `hal-watchdog` thread inside the HAL, with its gate
unchanged: it toggles the pin only while no executor is stuck, the bus
has no fault and no controlled power cycle runs (hal.md, "Watchdog").
The dispatcher is not in the gate: that would add a way to cut power to
every reactor and isn't needed for safety, since with a dead dispatcher
the leases and TTLs expire and `hal-safety` switches the outputs off.

### 3.4 Two listeners per serving process

* `<name>.sock` for the stack's own processes;
* `<name>.ext.sock` for the manager, served by a second dispatcher.

So the stack's dispatcher can run real time, and outside requests are
handled at normal priority, never in front of a reactor's.

### 3.5 Threads

| Process | Threads |
|---|---|
| HAL | `cq-dispatch`, `cq-dispatch-ext`, executors, `hal-safety`, `hal-maint`, `hal-watchdog`, pipe watcher |
| reactor | `cq-dispatch`, `cq-dispatch-ext`, lanes `api`, `lifecycle`, `measure`, coordinator, adapters, scripts, measure, script-completions, shutdown, pipe watcher |
| supervisor | `cq-dispatch`, `cq-dispatch-ext`, lane `api`, `sup-presence` (presence notices), `sup-*` monitoring |
| datalogger | `cq-dispatch`, `cq-dispatch-ext`, lane `store`, committer, shutdown writer, pipe watcher |
| manager | tokio (2 workers, blocking pool for SQLite and `query`), `cq-dispatch` (presence notices, `ping`), pipe watcher |
| web | tokio, live thread |

Every thread of the HAL, reactors, supervisor and datalogger lives as
long as its process (or its script or measurement); none is created per
request. Signals are handled by a `signal-hook` thread or a `signalfd`,
not tokio.

## 4. The command queue

### 4.1 Sockets

Unix sockets of type `SOCK_SEQPACKET`:
* **Whole messages.** Each `send` is one message and each `recv` returns
  exactly one. A non-blocking send queues the whole message or fails with
  `EAGAIN`; it never writes part of one. That keeps `EAGAIN` simple to
  handle, whether as an error or by retrying the same message: a stream
  socket would be left mid-message.
* **Concurrent sends.** Several threads may send on one connection; each
  message arrives whole. Executors send replies directly.
* **Peer death** is seen at once (EOF, `POLLHUP`). `SO_PEERCRED` gives the
  peer's pid for logs.
* **Fits the existing code:** directory 0700, socket 0600, the same
  stale-socket handling, `epoll` and `poll` like any fd.

The header's length prefix is a check, not the framing: a message whose
prefix doesn't match the received length is a protocol error, and the
connection is closed.

### 4.2 Messages and buffers

* **Size.** `MAX_MESSAGE` = 4 KiB, header included (32 B request
  header, 24 B reply header): one page, so the kernel never needs a
  larger contiguous allocation (2), and every buffer is small and fixed.
  There is no fragmentation. A larger message is refused with
  `TooLarge`: by the sender for a request, by the server (an error
  reply) for a reply. Nothing needs more: state travels as keyed
  entries, in slices; history is derived from checkpoints; resume state
  comes in chunks of entries.

  **The rule: every message type is below `MAX_MESSAGE` by
  construction.** Each message is either of fixed shape, or a list
  filled item by item up to the limit, where the largest item plus the
  envelope fits (so a slice always holds at least one item). Health data
  travel as keyed state in the stream (5.1), one small value per key.
  The bounds are checked, and texts cut, where data enters the stack,
  never by cutting a message:

  | Bound | Value | Checked |
  |---|---|---|
  | `MAX_VALUE_BYTES` | 2 KiB, one encoded value | where it is set: `set_value`, `manual_set` (`InvalidArgument`), a script's write (script error) |
  | `MAX_KEY_BYTES` | 128 B, one key | where the key is created: at load for declared keys (a script with a longer variable, field or handler key fails to load), at run time for dynamic ones (timer ids: a script error) |
  | `MAX_META_TEXT` | 512 B, a key's metadata free texts together (description, unit, label, group, …) | where declared: a script error at load |
  | `MAX_EVENT_TEXT` | 1 KiB | every free text, cut where it is made: event texts (`script_error`, `script_log`, …), error texts in replies, and the texts in health and info (`last_error`, `stopped_reason`, `last_exit`, a slot's or fault's `detail`, datalogger alerts). An event's texts together are at most `MAX_EVENT_TEXT`. `current_op` is an operation's fixed name |
  | `MAX_KEYS_PER_SCRIPT` | 256, the keys of one script (its `script/` fields and its `run/` keys: timers, last runs) | where a key is created: at load (a load error) or at run time (a script error) |
  | `MAX_PENDING_PER_SCRIPT` | 100, pending one-shots and queued events of one script, in memory (8) | at the `emit`, `emit_after` or `on(after(..))` that would exceed it: a script error of that run |
  | `MAX_SCRIPTS_PER_REACTOR` | 16 | by the manager (`validate_config`, create, `add_device`), together with a check that the encoded `join` and run configuration fit |
  | lease holder name | 64 B | `acquire` (`InvalidArgument`) |

  Device ids are at most 64 B, experiment folder names about 90 B
  (timestamp and a sanitised name of at most 64 characters).

  **Who sets the numbers.** WP2b defines every bound and `MAX_MESSAGE`
  as constants in `chibio-api`; the packages that check a bound use
  those constants. The size test ("Message sizes", WP13b3; the earlier
  packages add their message types to it) measures the encoded size of
  every message type against them. The values in this section are the
  proposed ones until that test has run (14).

  **Size per message** (MessagePack with named fields, header
  included; the largest encoding under the bounds as the size test,
  `chibio-cq/tests/message_sizes.rs`, measured it in WP13b3; "estimate"
  where no test measures it yet):

  | Message | Size | Bounded by |
  |---|---|---|
  | a control call or reply (`ping`/`PingInfo`, `lifecycle_state`, `run`, `stop`, `activate_script`, `release_manual`, `manual_keepalive`, `presence_ping`, a presence notice, `open_experiment`, `time_status`) | 50–300 B; measured: `run` 174 B, `stop` 153 B, `lifecycle_state` reply 159 B, a presence notice 131 B, `restart_reactor` 106 B, `open_experiment` / `close_experiment` 129 B, `time_status` reply 165 B | fixed fields; ids and folder names as above; `manual_keepalive` at most 17 resources |
  | `set_value`, `manual_set` (request and reply) | at most about 2.3 KB | `MAX_KEY_BYTES` + `MAX_VALUE_BYTES` |
  | one state entry (key, value, metadata) | at most 2962 B | `MAX_KEY_BYTES` + `MAX_VALUE_BYTES` + metadata (`MAX_META_TEXT` and fixed fields, about 0.9 KB); the metadata holds no value of its own |
  | a `value` message, a `resume` chunk, a `Values` stream item | below 4 KiB, at least one entry; a chunk with one maximal entry 3138 B, a `Values` item 3077 B | filled entry by entry; the largest entry plus envelope (experiment, generation and index in a chunk, the device in a stream item) is about 3.3 KB. The datalogger fills its `Values` items afresh, entry by entry |
  | a `checkpoint` message (`commit` and `sync` flags) | about 6 B | fixed |
  | a `Checkpoint` item | 169 B | fixed fields: device, the datalogger's `seq`, wall and monotonic time, `commit`, `sync` |
  | an `event` message, an `Events` item | below 4 KiB, at least one event; one event at most 1057 B, an `Events` item with it 1312 B | split between events; one event at most about 1.5 KB (small fixed fields, its texts together at most `MAX_EVENT_TEXT`); a sender's event carries no number, device or times. The datalogger adds them and fills its own items afresh, event by event, never one item per incoming message, so an item stays below 4 KiB |
  | the `Reset` item | 30 B | fixed |
  | `join` | about 170 B per script (name, path, SHA-256 in hex, the name again in `activate`); 16 scripts with 16 B names and 40 B paths, all activated: 3084 B | `MAX_SCRIPTS_PER_REACTOR` and the manager's size check of the set |
  | the reactor's `joined` event (the scripts' names and hashes; their declarations are in the experiment's `scripts` table) | 16 scripts with 32 B names: 1721 B | `MAX_SCRIPTS_PER_REACTOR` |
| `manual_measure` request and reply (`MeasureResult`) | at most about 600 B | at most 11 bands, 13 illumination outputs; a spectrum reading about 25 B |
  | HAL `measure_spectrum`, `read_temperatures`, `sim_snapshot` | 0.1–1.3 KB | fixed: 11 bands, 13 outputs, 4 pumps |
  | HAL `info` (`ReactorInfo`) | about 1 KB, at most 4033 B (faulted 1417 B) | 13 outputs, 4 pumps; at most 17 leases (one resource each at least), holder names 64 B. A faulted device has no leases and no outputs, so its fault detail (`MAX_EVENT_TEXT`) never adds to them (at most about 1.5 KB) |
  | HAL `hal_info` (`HalInfo`: backend, version, `started_at`, `SafetyConfig`) | 426 B | fixed fields; static, read once (no `uptime`: derived from `started_at`) |
  | HAL `health` (`HalHealth`, the supervisor's only) | about 0.6 KB (healthy 10 B, bus state 30 B, watchdog state 30 B, 8 slots about 50 B each); a page at most 3538 B | paged by slot: the first page holds the HAL-wide part (texts at most 2 × `MAX_EVENT_TEXT`), then slots until full (one slot at most about 1.2 KB); normally one page |
  | a health key in the stream (`hal/…`, `system/…`, `datalogger/…`) | 30–150 B, with a text at most about 1.2 KB | one small value per key (5.1), texts `MAX_EVENT_TEXT`; travels as an entry of the supervisor's `value` messages or a `Values` item |
  | HAL `wait_events` (`ActionEvents`) | at most 2307 B | at most 16 completions per reply (about 120 B each); the rest come with the next call at once, as it continues after the last `seq` |
  | HAL `fault_list` | at most 3963 B | at most 16 active faults (`fault_inject` refuses more; sim and tests only) |
  | HAL `devices`, `scan` (and the supervisor's `rescan`) | a `DeviceSummary` (device, slot, state, LED version) per slot, 8 slots with 64 B ids: 937 B | the slot count; leases, outputs, pumps, pulses, heater lock and counters only in `info(device)` (≤ ~3.6 KB) |
  | datalogger `health` (liveness only: incarnation, healthy) | about 50 B | fixed fields; its health data are `datalogger/…` keys |
  | datalogger `flush` (`FlushReport`) | about 50 B per device; 32 devices 2446 B | at most 32 devices listed, the rest counted |
  | `listen` request | about 80 B per device in `after`; 32 devices 2484 B | the devices of one board; 32 fit |
  | the `Start` item | `Start` 53 B, a `DeviceStart` 196 B | split: `Start {incarnation}`, then one `DeviceStart` item per device |
  | a `History` item | about 100 B, at most 2313 B | one value (`MAX_VALUE_BYTES`) with its variable name (`MAX_KEY_BYTES`), the row's `seq` (the datalogger's), times, segment and slot |
  | `Committed`, `Connection` items | 132 B, 121 B | fixed fields |
  | an error reply | at most 1201 B | one text, cut to `MAX_EVENT_TEXT` |

  The manager's tarpc API to the outside clients has no such limit.
  Large payloads go through the database, not the queue:
  `experiment_state` is answered by the manager from the database.
  **Script sources never travel over the queue**: scripts are named by
  path and hash (6.3).
* **Buffers, per link** (`SO_SNDBUF`, with `SO_SNDBUFFORCE` as root, on
  both the connecting and the accepted socket; without root it falls back
  to what `wmem_max` allows, with a warning):

  | Link | Size |
  |---|---|
  | call connections (one call at a time) | 256 KiB |
  | multiplexed connections, subscriptions | 1 MiB |
  | data-stream connections to the datalogger, one per sending thread: per reactor its scripts + 3 (coordinator, lanes `api` and `lifecycle`; up to 19), in the supervisor its few publishing threads; about 160 for 8 reactors | 256 KiB each, so a stalled datalogger ties up at most about 40 MiB; a full state larger than that waits in its blocking send (5.1) |
* **Socket hygiene.** Every socket is `SOCK_CLOEXEC` (the supervisor
  spawns children). Every send uses `MSG_NOSIGNAL`. `EPIPE`, `ENOTCONN`
  and `ECONNREFUSED` mean the peer is gone. `ENOBUFS` and `ENOMEM` mean
  "not delivered", like `EAGAIN`.

### 4.3 Header, hello and codec

All integers little-endian.

**Request**

| Field | Type | Meaning |
|---|---|---|
| `total_len` | u32 | the whole message; must equal the received length |
| `kind` | u8 | 1 request, 2 one-way, 3 reply, 4 stream item, 5 hello |
| `flags` | u8 | reserved, 0 |
| `command` | u16 | method id within the service |
| `sender` | u32 | the sender's pid, for logs; checked against `SO_PEERCRED` |
| `request_id` | u64 | chosen by the client, unique per connection; 0 for one-way |
| `deadline` | i64 | absolute `CLOCK_MONOTONIC` time in ns; 0 = none |
| `data_len` | u32 | body length |
| `data` | bytes | MessagePack of the argument tuple |

**Reply**

| Field | Type | Meaning |
|---|---|---|
| `total_len` | u32 | as above |
| `kind` | u8 | 3 |
| `status` | u8 | 0 ok; 1 domain error; 2 refused (expired, busy, too large, unknown command, protocol error) |
| `command` | u16 | echoed |
| `sender` | u32 | the server's pid |
| `request_id` | u64 | echoed |
| `data_len` | u32 | body length |
| `data` | bytes | MessagePack of `T`, of the domain error, or of the refusal reason |

* **The absolute deadline** keeps a switch-on from running after its
  caller gave up (design.md §3.2). A relative deadline rebuilt on
  arrival becomes fresh again when the request waited in a socket buffer;
  `CLOCK_MONOTONIC` is the same for every process on the machine, so an
  absolute one can't. Each side reads it with its own `clock_gettime`.
  The outside clients put the same absolute deadline into their tarpc
  requests (4.7), so a stalled manager can't make it fresh either.
* **The status byte** separates the server's domain answer from a
  refusal by the queue, without an envelope in the body.

**Hello.** The first message on a connection, from the client: the
service name, the build version, the client's name
(`reactor-<id>/adapters`, …) and the client's own `instance_id`
(random per process start). The server answers with its build version
and an `instance_id`, random per process start; on a mismatch it closes
the connection and logs it.
* The client sends the hello and its first request back to back; the
  server checks the hello before anything else on that connection. A
  switch-off on a new connection to a stalled server therefore waits in
  the socket buffer instead of failing while the client waits for the
  hello's answer.
* All binaries are built from one commit (design.md §3.6), so there is no
  protocol hash. The hello turns a deployment mistake into a clear error.
* A changed `instance_id` on reconnect tells any client that the server
  restarted.

**Body codec: MessagePack** (`rmp-serde`, named fields): the only binary
format that encodes every type unchanged (2); a standard format, so
`chibioctl cq-decode` turns a capture into JSON; exact for floats.

### 4.4 Client side

**One connection per thread.** A `CqClient<S>` holds the socket path and
options, and keeps a connection per thread that uses it, made at that
thread's first call, in a `std::thread_local!` map keyed by the client's
id. The connection closes when its thread exits. (Not the `thread_local`
crate's `ThreadLocal`: it hands a dead thread's value, maybe with an
unread reply, to a later thread with the same id.)

A call: encode; `send(MSG_DONTWAIT)`; `poll` its own connection until the
deadline plus 250 ms grace; `recv`, discarding a reply with an older
request id (a late reply to a call that timed out); decode. No lock, no
receiver thread, no hand-off; a thread has at most one call outstanding.
`Arc<dyn Reactor>` stays shareable, so coordinator, adapters, scripts
and measure code are written as before, and each script thread gets its
own HAL connection without noticing.

| Event | Result for the caller |
|---|---|
| `EAGAIN`, `ENOBUFS` on send | `Unavailable("busy")`, not delivered; the connection stays. On a call connection this practically can't happen; a stuck server shows there only as a timeout |
| larger than `MAX_MESSAGE` | `TooLarge`, not delivered |
| no reply by deadline + grace | `Timeout`, outcome unknown; the connection stays and the late reply is discarded |
| EOF, `ECONNRESET` | `Unavailable`, outcome unknown; reconnect at the next call |
| reply status 2 | `Timeout` (expired), `Unavailable` (busy, shutting down) or `Internal` (unknown command, protocol error) |
| connect fails | `Unavailable` (`Timeout` if the connect time runs out). The connect time is 1 s, but for `safety` calls the call's own deadline, so a switch-off from a new thread isn't lost to a slow accept |

There are no retries (design.md §3.5).

* **`CqMux`**, a multiplexed connection for the one client that needs
  many calls in flight: the manager, on tokio. `AsyncFd` around the
  socket and a map from request id to waiter.
* **`CqListen`**, a listener connection: it sends `listen` as a one-way
  message, then only receives stream items until it is dropped.
* **One-way senders** never wait for an answer. The cq send itself
  reports `EAGAIN` as an error; what follows is the sender's policy.
  `sup-presence` is one thread on one connection and retries about once
  a second (7). The data stream to the datalogger goes over one
  connection per sending thread, thread-local like a call connection:
  each thread sends its own data on its own connection, non-blocking,
  with no lock and no sender or connect thread. Only a thread's full
  state after its (re)connect is sent blocking, on its own connection
  (5.1, "Full buffers").

**Connection counts.** Per reactor about 10 connections to the HAL
(adapters, coordinator, one per script, measure threads) and one per
sending thread to the datalogger (its scripts + 3, 4.2); none to the
supervisor: fewer than 250 for 8 reactors. Idle
connections cost almost nothing. A thread that calls once and ends would
reconnect each time (connect and hello, an estimated 0.2–0.5 ms on the
device; V0 didn't measure it, V3 does); requests are therefore answered
by long-lived threads.

### 4.5 Server side

**The dispatcher.** One thread per listener (`cq-dispatch`,
`cq-dispatch-ext`). It runs `epoll` over the listening socket and its
connections, reads at most 16 messages per connection per wake-up,
round-robin, so one busy client can't starve the others, checks the
header and the hello, and dispatches by the method's **class**.

| Class | The dispatcher | Who replies |
|---|---|---|
| `Inline` | runs the handler itself | the dispatcher |
| `Deferred` | validates, then queues a job with a `Responder` on a thread that already exists | whoever finishes the job: an executor, the event hub, `hal-safety`, `hal-maint` |
| `Lane(name)` | queues the request on that lane | the lane's thread |
| `OneWay` | runs the handler; no reply | — |
| `Listen` | starts a subscription (5.2) | stream items |

A **lane** is one long-lived thread with a FIFO queue for one kind of
slow work. Every method's class is in rpc-methods.md.

**Rules for the classes.**
* **`Inline`** handlers take only leaf locks (never held across I/O, a
  compile or a script run), make no cq call and wait for nothing. A debug
  build asserts they take less than 5 ms. The lock audit is in
  rpc-methods.md.
* **Lanes are cut so that a stop never waits behind unrelated slow
  work.** In the reactor `manual_measure` (up to 60 s) has its own lane;
  the stops are on the `lifecycle` lane, where they wait for the
  lifecycle lock anyway.
* **HAL switch-offs that need several jobs** (`all_off`,
  `all_off_everywhere`, the safety pass of `release` and `force_release`)
  are `Deferred` with a join counter: the last job to finish runs the
  completion and replies. No thread waits.
* **A handler that makes a cq call** is on a lane, never `Inline`
  (supervisor `rescan` asks the HAL).
* **The HAL has no lane.** Device operations run on the slot's executor,
  scans and re-probes on `hal-maint` (a requested scan joins a running
  one), expiries on `hal-safety`. The dispatcher only queues and records
  whom to answer.

**What a lane costs.** Requests on a lane wait for the ones in front of
them. That is intended: the reactor's lifecycle calls serialise on the
lifecycle lock anyway, the `api` lanes run only short calls, and the
manager waits for each lifecycle answer before it sends the next message
to that reactor.

**Deadlines.** Every method is `read`, `mutate`, `always` or `safety`
(`switch(…)` decides per request: `safety` if it only switches off).
* `read` and `mutate` requests are dropped once expired: by the
  dispatcher before dispatching (answered `refused: expired`), by a lane
  when their turn comes, by an executor when the job starts.
* `safety` and `always` are never dropped. `safety` jobs go to the front
  of the executor queue. *(Changed 2026-12-17, user decision D1: a
  client's switch-off stays in order in the executor queue, so it can't
  overtake an older switch-on of the same client; only the HAL's own
  safety passes and all-offs go to the front. hal.md 9.2.)*

So a switch-on never runs after its deadline, and a switch-off is never
dropped (design.md §3.2).

**Closing never drops a request.** On EOF or `EPOLLHUP` the dispatcher
first reads and dispatches everything still queued on the connection,
then closes it. A client that timed out and left has still delivered its
switch-off (its reply is dropped).

**Order.** One connection's requests are handled in the order sent, and
`Deferred` jobs are queued in that order. With the absolute deadline this
keeps stale "on" requests from overtaking newer ones on one connection.
The adapters serialise their calls through the `StepLock`, each answered
before the next. Calls on different connections are not ordered (two
unserialised threads; the manager's ordinary and urgent connections);
the per-lease sequence number (4.8) closes that for the HAL's outputs.

**Replies from other threads.** A `Responder` holds an `Arc<Conn>` that
owns the fd (`OwnedFd`) and the request id; raw fd numbers are never
kept.
* `respond` sends with `MSG_DONTWAIT | MSG_NOSIGNAL`. On `EAGAIN` it shuts
  the connection down: the client sees EOF, its outstanding calls fail as
  "outcome unknown", and it reconnects.
* A `Responder` dropped without an answer sends `Unavailable`.
* A reply to a closed connection is dropped.
* After a `shutdown()` the dispatcher removes the fd from `epoll` at
  once, so a level-triggered `HUP` can't spin the loop. The fd closes with
  the last `Responder`.

**Stuck detection.** For the RT children (HAL, reactors) the
supervisor's liveness polls (the HAL's `health`, a reactor's `ping`,
both `Inline`) time out when a dispatcher hangs, and the supervisor
restarts the process. The non-RT children (datalogger, manager) may be
starved of CPU by the RT processes for a while without being broken: the
supervisor judges them by their exit or by a much longer timeout of
their liveness call (the datalogger's `health`, the manager's `ping` on
`manager.sock`; 60 s to start with; WP14 sets it), so a starved child
isn't killed in a loop.

**Start-up and shutdown.** A process binds only once ready (the HAL
after `HalCore::start`). On SIGTERM, or EOF on the supervisor's pipe (7):
stop accepting, `shutdown()` every connection, then the process's own
shutdown (HAL: all-off, watchdog low). Later replies are dropped.

### 4.6 What the HAL core needs

The dispatcher must not wait, so the HAL's operations get a completion
form:

```rust
fn set_outputs_then(&self, dev, lease, levels, ttl, deadline: Option<MonoTime>,
                    done: impl FnOnce(HalResult<()>) + Send + 'static);
```

* `device_op_until` already builds a job and a reply; the completion form
  passes `done` as the reply.
* **A device that moved:** the job re-submits itself to the new slot's
  executor, with the remaining re-route count (up to three).
* **The synchronous wrappers** call `_then` and wait for `done` through
  the `Clock` (`wait_take_until`), so the virtual-clock tests and the
  in-process users (tests, `chibioctl script test`, `chibio-hal-diag`)
  keep their interface.
* **`wait_events`** registers its `Responder` with the `EventHub`;
  `notify` answers every waiter whose `after_seq` is covered; expiry runs
  on `hal-safety`. One implementation for the in-process and the cq path,
  in virtual and real time.
* **The deadline** is an explicit argument.
* **Scans** (`scan`, `reset_fault`, `reprobe_slot`) are queued for
  `hal-maint`, which calls `done`.

### 4.7 One declaration, two transports

Each service is one table given to the `service!` macro (`macro_rules!`)
in `chibio-cq`:

```rust
service! {
    service Hal: HalTraits, socket "hal.sock", errors HalError;
    1  info(device: DeviceId) -> ReactorInfo                 [Inline,   read,   DEFAULT];
    14 set_outputs(device: DeviceId, lease: LeaseId,
                   levels: Vec<OutputLevel>, ttl: Option<Duration>) -> ()
                                                             [Deferred, switch(levels), DEFAULT];
    …
}
```

Command numbers are explicit and checked unique. **The macro generates
the wire layer only:** ids, classes, kinds, deadline groups; a request
and reply type per method and their codecs; the cq dispatch table, which
calls a generated `…ServerOps` trait with one flat method per row; the
tarpc service with the absolute deadline as an extra argument, and its
async client.

**The adapters are hand-written** (short, rarely changed): the cq
clients implementing the `chibio-api` traits (`Controller`, `Reactor`
through `.device(id)`, `HalAdmin`, …); the `…ServerOps` implementations
mapping flat methods onto the traits and completion forms; the manager's
forwarding, one generic function per service. Generating the mapping
onto traits with `&str` and slice arguments would make the macro large
for little gain. Every component is written against the `chibio-api`
traits, and the in-process core, the cq client, the tarpc client and
test fakes are interchangeable (design.md §2.2). A new method goes into
its table and its trait; the compiler points at each adapter.

| Crate | Content | Used by |
|---|---|---|
| `chibio-cq` | the transport, the macro, the service tables and wire types, the cq clients and servers; no tokio, no tarpc | every process |
| `chibio-manager` | lib: the tarpc services and async clients, from the same tables; bin: the manager | web, `chibioctl`, manager |

Both crates expand the same table, so the list exists once, and the
control processes link neither tarpc nor tokio.

**Values JSON can't carry.** MessagePack carries NaN and infinity; JSON
doesn't. The round-trip tests cover both transports, and the manager
refuses with a clear error a non-finite float it can't pass on.

### 4.8 The per-lease sequence number

* The cq `HalClient` numbers each output request per lease (`set_outputs`,
  `run_pump`, `pulse`, `stop_pumps`), with an atomic counter per lease
  shared by all threads.
* The HAL keeps the highest number applied per lease and refuses a lower
  one (`refused: stale`, which the caller sees as `Timeout`) without
  applying it. The number is forgotten with the lease.
* `seq` 0 means no number: never refused, and it doesn't change the
  highest number applied.
* The number is part of the wire request, not of the `Reactor` trait;
  the in-process `HalCore` and its callers don't see it.

**A switch-off is never refused as stale.** `set_outputs` with all levels
0, `run_pump` with duration 0, `stop_pumps` and `release` are applied
whatever their number; the highest number becomes the larger of the two,
so an older "on" arriving after them is still refused. A stale off after
a newer on still switches off, the safe direction; the output stays off
until the reactor's next request. Refusing an off is never worth the risk
that the number is wrong. `pulse` is a switch-on and is checked.

**Why this is safe.**
* A reactor's output requests are all sent under the adapters'
  `StepLock`, each answered before the next, so numbers increase in send
  order.
* Two requests on one lease arrive out of order only if the first one's
  caller already gave up (`Timeout`). A `stale` refusal always goes to a
  caller that stopped waiting.
* The adapters record an output as applied only on success and re-send
  their desired state after a failure, so a refused request is superseded
  or sent again.

**The rule it depends on:** all output requests on one lease come from
serialised senders with one counter. The reactors' adapters are;
`chibio-hal-client` sends one call at a time. The manager's ordinary and
urgent connections are not ordered against each other (6.1), so it
forwards outside clients' output requests with `seq` 0. WP3 checks every
lease holder against this rule and writes it down.

## 5. The datalogger

### 5.1 The data stream

`chibio-datalogger` is the collector of the collector proposal (its
§3.1–3.5) on the command queue. It takes the data stream and nothing
else:
* each reactor's **state**, as keyed entries (below), changed entries
  only, latest value wins: one continuous stream of key and value pairs;
* each reactor's **checkpoints**: everything sent before a checkpoint
  gives a consistent state, and the history is derived from them
  (below). A checkpoint is an offer: "this is a consistent state; you
  may commit it". With `commit` it is a command: commit exactly this
  state now; with `sync` also force it to flash. It carries nothing
  else;
* each reactor's **event records**, sent without acknowledgement. They
  are the only records on the wire. Each is made by the runtime with
  small fixed fields; its free texts are cut to `MAX_EVENT_TEXT` when it
  is made (4.2);
* the supervisor's system state, latest value wins, in memory only;
* one commit per `commit_interval` (60 s by default) for all devices,
  and one at each commit checkpoint.

All of it arrives as three one-way methods: `value` (keyed entries),
`event` (event records) and `checkpoint(commit: bool, sync: bool)`
(`sync` implies `commit`). The supervisor sends `value` and `event`
only, without checkpoints; its entries apply as they arrive, newest
version per key.

**The senders number, stamp and name nothing in their messages.**
* **The device** comes from the connection. Every sending thread has its
  own connection (4.4) and names device and thread once, in the hello
  (4.3, client name `reactor-<device>/<thread>`; as built
  `reactor-<device>/<thread name>-<n>`, numbered per OS thread, and
  `reactor-<device>/coordinator`, so "the same name reconnects" holds
  within one OS thread);
  a device has several connections. The hello also carries the
  process's `instance_id`, the reactor's incarnation. The supervisor's
  connections (`supervisor/<thread>`) are the system sender, without a
  device.
* **Order** comes from the connection, and only within it: one
  connection's messages are processed in the order they were sent, so
  the datalogger knows which of its events and values precede which of
  its checkpoints. Between connections there is no order; threads
  that don't synchronise are unordered anyway. Where two threads write
  the same key, the versions decide (below).
* **Nothing arrives twice:** a send is either delivered or fails with
  `EAGAIN` and is lost (its events kept for the next connection, if
  there is room), and values are idempotent, so the
  datalogger needs no duplicate detection.
* **Gaps are reported by the reactor**, which knows when it drops events
  (`event`, below); there is no gap detection by numbers.
* **The datalogger numbers** what it receives, per device (the system
  sender counts as one): each event and each history row gets the next
  `seq` of the device's counter when it is applied (below: an item held
  behind a commit checkpoint is applied after that commit). At start the counter continues from the
  highest `seq` stored for the device in the open experiment; within one
  incarnation it never goes back, also across experiments. The database
  key is `(dev, seq)`. Uncommitted items in the stream (5.2) carry these
  numbers too, so `listen`'s `after`, `watch_next`'s cursor and
  `history`'s paging use them. After a datalogger restart, numbers of
  the old incarnation that were never committed are given again; the
  `Reset` item (5.2) is all the handling this needs.
* **The datalogger stamps the times**: every event and every checkpoint
  gets the wall time and the monotonic time at which the datalogger
  reads it from the connection, also when it is then held. Everything
  else is resolved when the item is applied: its `seq`, and the
  experiment, the segment, the slot and the time base from the device's
  state as it stands then (pending updates included), so an event
  belongs to the experiment its device's `run/experiment` names at that
  point of the stream. The experiment time is computed from the
  monotonic stamp and that time base (below).
  The wall time is tentative while the supervisor's `system/time` says
  the clock isn't trusted, and until the first system state after the
  datalogger's start says anything. A timestamp is late by the time the
  item waited in the socket buffer, normally milliseconds; a datalogger
  starved of CPU by the RT processes (up to the 60 s of 4.5) stamps that
  much late. Accepted: the history's resolution is one checkpoint
  anyway, and control uses the reactor's own monotonic clock.
* **Tentative wall times are corrected** once the clock is trusted, as
  far as is cheap: each record and each `state_commits` row keeps its
  monotonic stamp and the boot ID, so when `system/time` turns trusted
  the datalogger rewrites the tentative wall times of the current boot
  from the trusted wall clock and the monotonic stamps, and clears their
  flag. Rows of an earlier boot (a reboot without a trusted clock) stay
  tentative. Experiment time is never corrected.

**A reactor's state is a set of keys**, each with one value, on the
wire, in the datalogger, in the database and in the manager:

| Key | What |
|---|---|
| `var/<name>` | a declared variable |
| `script/<script>/<field>` | one `persist` or `state` field of a script |
| `run/…` | the run part: `run/experiment`, `run/generation`, `run/slot`, `run/segment`, `run/time_base` (the experiment time at a monotonic instant, and the boot ID), `run/active/<script>`, `run/timer/<script>/<id>`, `run/last_run/<script>/<handler>`, `run/config/<script>` (path and SHA-256, set at a first start: the run configuration); `run/continue_exp` only in resume chunks (6.4) |
| `status/…` | the reactor's status, one key per part; shown, never resumed |

* **An entry** is a key, a value or none, its version and optional
  metadata. An entry without a value removes the key (a timer that
  fired, a script that left).
* **Versions.** The reactor's store is synchronised and numbers each
  write, removals included, with the next value of one counter per
  process; the entry carries that number. The supervisor numbers its
  system state's writes the same way. Two threads can write the same
  key (`set_value` from the `api` lane and the script that owns it);
  the datalogger keeps per key the entry with the highest version, so
  the order in which different connections' entries arrive doesn't
  matter. It keeps a removed key's version (without a value) until
  every connection the device had when the removal arrived has sent a
  checkpoint since or ended: a thread sends its writes before its next
  checkpoint, so no older value of that key can arrive after that.
  Versions are compared only within one incarnation of the sender;
  a new one starts the device's state over (below).
  (As built, WP13b1: a variable carries the store's version of its
  read, the store's last write; a script's fields the version of its
  last commit; its timers, last runs and active flag a version taken
  under its timers lock; the run context the version of its last
  change; the status a version taken when read.)
* **Values are plain data:** a scalar, an array or a map. The encoding
  describes itself, so the wire, the datalogger, the `state` table and
  the manager pass any value through unchanged. Declared variables keep
  their declared-type check where they are set (the reactor), so in
  practice only script fields carry arrays and maps. Consumers that need
  scalars check: a `record` variable whose value isn't a scalar of the
  history's types is logged as an error and gets no history row (the
  other variables' rows are written); the CSV export and the web's plots
  skip and log such a value too.
* **No value is a growing list:** every timer, last run and active
  script is its own key. Values, keys and keys per script are
  bounded (4.2).
* **Metadata:** type, owner, role, direction, unit, description,
  `record`, and the kind (`input`, `output` with its `persist` flag,
  `persist`, `state`, `run`, `status`). It travels in the first set
  after a new connection and when it changes; other entries carry only
  the value. Its free texts together are at most `MAX_META_TEXT`; it
  holds no value of its own.
* **`record` concerns only the history.** Every key is streamed,
  checkpointed and shown live whatever its flag; `record: true` only
  tells the datalogger which `var/` keys get history rows. The
  datalogger knows the flag from the metadata.
* **The semantics are per kind**, applied by the reactor: at a
  deactivation the reactor resets the script's `state` fields and its
  outputs with `persist: false` to their defaults and sends the changed
  keys; `persist` fields are kept. A resume restores only `var/`,
  `script/` and `run/` keys, never `status/`.
* **Who may write:** `set_value(key, value)` sets any key, ignoring
  direction and owner: inputs, script outputs, script fields, `run/…`.
  It is a debugging aid; nothing on the RPC side protects against
  malicious callers, and a script that owns the key overwrites it at its
  next write. Two exceptions:
  - the actuator variables (kind `Raw` and `RawConfig`, `hw.*`) are
    refused (`InvalidArgument`: use `manual_set`, with its session,
    dead-man switch and owner rules; the heater is refused there);
  - keys no writer stands behind are refused with `NotFound`: the
    manager forwards `set_value` to the device's reactor, whose keyed
    view maps `var/`, `script/` and `run/` onto its structures; a
    `status/` key has nothing behind it. The supervisor's system state
    has no writer at all.

  The web's HTTP API has its own, narrower rules.

**Full state as slices.** When a thread's connection is new (its
first send, a datalogger restart, a connection closed after a failed
send), the thread sends its full state: as built, every thread the
reactor's whole keyed view as last seen (not only the keys it writes;
the versions make the overlap harmless, and a change another thread has
read but not sent yet is in it too), plus
the removals it kept (below), as several ordinary `value` messages,
each a slice below `MAX_MESSAGE`, split between any two entries, then a
checkpoint. The datalogger applies them like any update: newest version
per key. A lost send closes the connection, so every connection starts
with a full set.

**Full buffers.** Live updates are small; a full state can be larger
than the socket buffer, and the datalogger runs below the RT senders.
There is no sender or connect thread and no lock on the send path:
every thread that produces data sends it itself, on its own connection.
* **Live sends** go directly from the thread that produces them (in a
  reactor a script thread after a handler run, the coordinator, the
  `api` and `lifecycle` lanes; in the supervisor its publishing
  threads), non-blocking.
* **When its connection is not up** (its first send, after the
  datalogger closed it, after an `EAGAIN` closed it), the thread
  connects at its next send, at most about once a second; a failed
  connect costs a quick error and the thread goes on. Once connected it
  sends the hello, its full state in slices and then a `records_lost`
  event if it dropped events (after the full state, so that a restarted
  datalogger knows the device's run when it numbers the event),
  **blocking**: a blocked send ends when the
  datalogger reads, or fails when its end closes; no time limit. Then
  it sends its own update, its queued unsent events and a checkpoint
  (from a reactor), and from then on non-blocking again. Only that
  thread waits; the others send on their own connections meanwhile.
  That is accepted: a (re)connect is rare, and a thread's full state
  normally fits into the socket buffer at once.
* **Kept removals.** The datalogger drops a connection's updates after
  its last checkpoint when the connection ends (below), and a thread's
  full state can't show what it removed. So each thread keeps the
  removals it made since its connection's last checkpoint and while it
  is not connected, and sends them with its next full state. A failed
  connect drops them: the datalogger that knew those keys is gone, and
  a restarted one starts without state.
* **While not connected** (the connect failed), values are not queued:
  the next full state carries them. Events go into the thread's
  unsent-event queue, up to `MAX_UNSENT_EVENT_BYTES` per thread, beyond
  it dropped and counted (`event`, below).
* **`EAGAIN` on a live send** (the datalogger far behind): that send is
  lost, its events go into the thread's unsent queue if there is room,
  and that connection is closed, so the datalogger never merges an
  incomplete batch (below: the end of a connection). That thread's next
  send reconnects as above.
* **A closed peer** reads as EOF on the `SOCK_SEQPACKET` socket and
  fails the thread's next send, which then reconnects. A thread that
  sends nothing (an idle script, a lane without work) doesn't
  reconnect; its keys reach a restarted datalogger through the
  coordinator: the coordinator's full state is the reactor's whole
  keyed view, every entry with its version, and the reactor's
  `cq-dispatch` holds the coordinator's connection in its epoll set
  (`EPOLLRDHUP`); the coordinator connects at the process's start.
  When that connection closes, `cq-dispatch` wakes the coordinator,
  which reconnects and sends; while the connect fails it tries again
  about once a second. The supervisor does the same with its thread
  that watches the processes, whose full state is the whole system
  state.

**The end of a connection** (EOF, also of a thread or process that has
ended) counts as a commit checkpoint for that connection's state: its
value updates and transactional events (below) after its last
checkpoint are dropped, and the device's consistent state, with that
connection's last checkpointed entries in it, is committed like at any
commit checkpoint (below), with every immediate event received on the
connection, those after the last checkpoint included. Unlike a commit
checkpoint, the device's other connections are not read first: they
commit at their own checkpoints and ends. It is written, never
discarded when the thread reconnects; a reactor crash loses only each
thread's updates after its last checkpoint.

**Immediate and transactional events** (2026-12-17, user decision).
Every event record carries a flag set by its sender; the datalogger
does no guessing by source. *Immediate* events are numbered, relayed
and stored as they are read. *Transactional* events wait in their
connection's buffer with its keys and are numbered, relayed and stored
at that connection's next checkpoint, in the run context of the
consistent state it makes; a connection that ends without one drops
them like its keys. The events a script handler run sends (`emit`,
`log`, its `script_error`) are transactional, and a run that sent one
always ends with a checkpoint, also without a key change; the reactor's
other events (coordinator, manual, lifecycle, HAL) and the supervisor's
are immediate.

**A new connection of a name that still has one** (a thread that
reconnects while its old connection still has unread messages): the
datalogger first reads the old connection to its end (everything
queued on it, then it closes it; that end is a commit checkpoint,
above), then reads the new one. **A restarted reactor** (a hello with a
new `instance_id` for the device): the datalogger first reads each of
the old incarnation's connections to its end the same way, each end a
commit checkpoint for its connection; then it starts the device's state
over (no keys, no kept versions; a `connection` item, 5.2), since the
new process's versions start again, and the new connections' full sets
and checkpoints rebuild it. The same for the supervisor's system state.

**Checkpoints are per connection.** A checkpoint on a connection says
that connection's messages so far form a consistent state of what it
sends. Each thread sends its events, values and checkpoints on its own
connection, each batch the whole update of one handler run or API write
(`set_value`, a manual change, an activation or deactivation), so its
stream between batches is always consistent. A thread checkpoints its
own connection: at the latest `CHECKPOINT_DELAY` (about 1 s) after its
first change since its last checkpoint, at the end of a batch that
finds it due, or when its wait's deadline, set to that time, runs out.
So threads that change something while the reactor is idle (manual
control) checkpoint too. The checkpoint is only the `commit` and `sync`
flags, normally both `false`. (As built, WP13b1: a thread checkpoints
after each handler run or write batch; the coordinator within
`CHECKPOINT_DELAY`.) **The device's consistent state** is the
combination of each connection's last checkpointed entries, newest
version per key. Consistency across threads (across scripts) is per
thread: accepted.

**The run context is state.** The experiment, the join generation, the
segment, the slot and the time base are `run/` keys, sent when they
change, checkpointed and resumed like any key; the reactor sets
`run/experiment` and `run/generation` at `run` and removes them at
`stop`, after its last commit checkpoint (8). At a checkpoint the
datalogger reads them from the consistent state: it writes the state
only into the open experiment that `run/experiment` names ("At each
commit", below), and the history rows take their segment and slot from
there.

**The time base.** `run/time_base` holds the reactor's experiment time
at one monotonic instant and the boot ID (8). The monotonic clock is the
same in every process of one boot, so the datalogger computes an item's
experiment time as the base's plus the monotonic time since its instant;
its wall time is the datalogger's own clock. An idle reactor has no time
base: its items get wall and monotonic time only.

**Commit checkpoints commit the device's state as it is at that
point.** The reactor sets `commit` at `run` (first start or resume),
`stop`, the restart for a wedged script and shutdown; it sets `sync`
too at a first start's `run` and at `stop`. Periodic commits never
sync.
* At a commit checkpoint on one connection the datalogger first reads
  the device's other connections to their current end, like `flush`
  (what is queued on them then; an end found there counts as that
  connection's end, without a commit of its own). So whatever the
  device's threads sent before the commit checkpoint, such as the last
  values of the script threads that `stop` shut down first, is in.
  A commit checkpoint carries the sender's whole keyed view (removals
  included), so a value another thread has read but not yet sent is in
  too; the versions make the overlap harmless.
* It commits the device's consistent state, the combination of its
  connections' last checkpoints, with the records received up to then,
  at once, not at its next interval.
* Until that transaction is done (with `sync`: on flash), it reads
  everything that arrives after it on any of the device's connections
  (values, events, checkpoints) but holds it back in the device's one
  held queue, unapplied and unrelayed; then it applies the held items
  in the order read. So the commit holds exactly that state, never a
  later update.
* A commit checkpoint whose consistent state names no open experiment
  (an idle reactor, or another experiment) has nothing to write: it
  completes at once and holds nothing.
* The held items count toward the datalogger's one byte bound
  (`MAX_HELD_BYTES`, "Memory bounds", below).
* SQLite runs in WAL mode with `synchronous=NORMAL`: every commit is
  atomic, but the last ones may be lost at a power cut. A `sync` commit
  runs with `synchronous=FULL`, so the WAL is synced to flash when it
  commits.

It is one-way: the reactor never waits for the datalogger, and nothing
answers. A commit that fails is not tried again (2026-12-17, user
decision; "A commit that can't be made", below): the device's hold
behind it ends, and the next commit writes its state; while the
datalogger stops, the drain writes it (5.3); with the datalogger down it
is lost like any item. Whoever needs certainty that a state is committed asks
the datalogger with `flush` (the manager, 6.2, 6.4).

**History comes from the checkpoints.** At each checkpoint whose
consistent state names an experiment (`run/experiment`) the datalogger
takes the `record` variables (`var/` keys whose metadata says
`record: true`) changed since the previous checkpoint and holds a
history row for it: one `records` row (the next `seq` of the device's
counter, the checkpoint's times, the segment and slot from the state)
and one `sample_values` row `(dev, seq, var, value)` per changed
variable.
* A `record` variable whose key was removed gets a row with a null
  value, so readers stop filling it forward there.
* A checkpoint that changed no `record` variable gets no row and no
  number.
* At the first checkpoint after the device's state starts over (the
  datalogger's start, a restarted reactor), at the first one of a
  segment, at the first one of a new run (`run/experiment` or
  `run/generation` changed, also in the same reactor process and
  datalogger) and at the first one after history rows were lost, it
  writes every `record` variable, so readers always have a starting
  value. Readers (`history`, the plots, the CSV export)
  fill forward.
* A variable that changed more than once within one coalesced checkpoint
  keeps only its last value in the history (at most `CHECKPOINT_DELAY`
  of resolution lost; handler runs are normally much further apart).

**The datalogger keeps per device a consistent state, and per
connection the updates since its last checkpoint**, for every device,
with or without an open experiment (idle reactors, manual control).
Updates go to their connection's pending set; at that connection's
checkpoint it merges them into the device's consistent state, newest
version per key (no full copy), and relays the entries that changed it,
then the checkpoint, in its stream (5.2). At the end of a connection it
drops that connection's pending set and commits (above). After the
datalogger's start, or a reactor's restart, a device has no consistent
state until its first checkpoint.

**At each commit** (the interval, a commit checkpoint, the end of a
connection, `flush`) it writes, per device whose consistent state's
`run/experiment` names the open experiment, the consistent state's
changed keys into the `state` table and deletes its removed keys, in the
same transaction as the events and history rows received up to the last
checkpoint; the highest `seq` among them, the checkpoint's stamps (wall,
monotonic, boot ID, experiment time, tentative) and the time written go
into the device's row of `state_commits`.
* At the first write after `run/generation` changes (a new join; also
  from unknown, after the datalogger's start) it replaces all the
  device's rows, so no key of an earlier join stays behind.
* A consistent state without `run/experiment` (an idle reactor), or
  naming another experiment, is relayed but never written, so an idle
  reactor never overwrites a stored state. Events of a device whose
  state names no open experiment are relayed and dropped at once, never
  held.
* A datalogger crash loses at most the last commit interval.

**Memory bounds.** The datalogger's queue, every device's held items
and everything not yet committed (events, history rows, transactional
events waiting for their checkpoint), has one byte bound
(`MAX_HELD_BYTES`, e.g. 4 MiB; a counter of encoded bytes). Applied
values only replace older values of the same key, so the state never
grows beyond the devices' keys. As built (2026-12-17, user decision)
the datalogger never stops reading its senders: when the queue is full
it sets `datalogger/alert/queue_full`, drops new events and history
rows and counts them per device (a `records_lost` event, source
`datalogger`, in the device's next commit), and a connection's held
values replace its older held values (a checkpoint between two of them
stands for both), so the held queue stays bounded too. Keyed values are
never dropped. So the senders' sends don't back up, their full states
don't wait, and the stack keeps running; the records of that time are
lost and marked.

**A commit that can't be made** (disk full, I/O error, a database busy
for long) is not tried again (2026-12-17, user decision). Its events
and history rows are dropped; the device's next successful commit gets
a `records_lost` event with their count, time range and `seq` range,
so the gap in the numbers is explained. The keyed state stays marked
as changed and accumulates, so the next commit writes a consistent
state; the next attempt is the next ordinary trigger (the interval, a
commit checkpoint, a connection's end, `flush`). The flushes waiting
for the failed commit get its error, and the device's hold behind it
is released. `datalogger/alert/commit` is set while commits fail.
Accepted: if the database can't be written, the records of that time
are lost.

**The tables:** `state (dev, key, value, meta)`, one row per key;
`value` holds scalars as SQLite values and arrays and maps as JSON text;
`meta` the key's metadata as JSON. `state_commits (dev, seq, t_wall,
t_mono, boot_id, t_exp, t_tentative, written_at)`; `records` also keep
`t_mono` and `boot_id`, for the wall-time correction. History is in
`records` and `sample_values`, for declared variables marked `record`
only and only when they change, so the tables aren't bloated;
`sample_values` has an index on `(dev, var, seq)` for filling forward.
`query` reads the current state with plain SQL.

| Call | Class | What |
|---|---|---|
| `event` | `OneWay` | event records, without number, device or times. A live send that hits `EAGAIN` is lost and closes that connection ("Full buffers", above). While not connected (the datalogger down), each thread keeps its unsent events, those of a lost send included, in order, up to a byte cap per thread (`MAX_UNSENT_EVENT_BYTES`, e.g. 64 KiB), and sends them after its full state when it reconnects. Beyond the cap it drops new events and counts them, and its next connection sends its full state, then a `records_lost` event (the count, and the time range if known), its kept events and, from a reactor, a checkpoint. Each record is marked immediate or transactional (above). The supervisor sends none (user decision 2026-12-17; docs/todos.md, "Process deaths in the experiment's records") |
| `value` | `OneWay` | changed keyed entries, each with its version: a reactor's, or the supervisor's system state (no device). A `value` or checkpoint whose send is lost closes that connection, so the datalogger never merges an incomplete batch (above: full state, end of a connection) |
| `checkpoint` | `OneWay` | `checkpoint(commit: bool, sync: bool)`, a reactor thread's checkpoint of its connection (above) |
| `flush` | `Deferred` | a barrier: commit everything received up to now, answer when committed (below); from the manager before it reads a resume state and after the `stop`s of an end (6.2) |
| `open_experiment`, `close_experiment` | lane `store` | from the manager; `open_experiment` is idempotent; `close_experiment` commits, runs a `TRUNCATE` WAL checkpoint and closes the database. A `TRUNCATE` that finds a reader is not an error: it is logged, the database is closed anyway, and the next WAL checkpoint on that database finishes the job |
| `listen` | `Listen` | the subscription (5.2), the manager's only |
| `health` | `Inline` | from the supervisor: liveness only (incarnation, healthy); the health data are `datalogger/…` keys in its own stream |

**It offers no queries to others.** It stores what it gets and checks
nothing against it. Its only reads: at start the current-experiment
pointer (a file); at start and at `open_experiment`, in that
experiment's database, its end mark, its clean-stop mark (5.3) and per
device the highest `seq` (to continue its counters) and the last commit
(for the `records_lost` event of a restart, 5.3).

**`flush` is a barrier.** The `datalogger.ext.sock` dispatcher posts it
to `cq-dispatch`, the dispatcher of the senders' connections. That
thread reads each connection to its current end, with a bounded amount
of work per connection (what was queued on it when the barrier
arrived), so the last events and checkpoints of a reactor (a commit
checkpoint sent just before included, also from a process that has
ended) are read. Then it puts the barrier into each device's held queue
as a marker, behind everything read before it, and queues a commit on
the committer. `flush` answers only when every item read before the
barrier is applied and committed: for a device that is holding behind a
commit checkpoint, once its marker comes out of the held queue and the
commit after it is done.

**The system state, health included,** is keyed state like a reactor's:
one small value per key, only changes sent, everything after a
(re)connect, in slices. Clients get it from the manager like any other
state (`state` with no device, 6.6).

| Keys | Published by | Content |
|---|---|---|
| `hal/…` | the supervisor, from its liveness poll of the HAL's `health` (so the HAL needs no link to the datalogger) | `hal/healthy`; `hal/bus` (state, `last_error`); `hal/watchdog` (state, `stopped_reason`); `hal/slot/<slot>` (slot and executor merged: content with its `detail`, `stuck`, and `current_op`, `busy_for`, `queue_len` only while stuck); `hal/counters` (mux resets, transient errors, failed bursts, watchdog kicks), at most every 10 s |
| `system/…` | the supervisor | `system/process/<name>` (HAL, datalogger, manager: process state with `last_exit`); `system/reactor/<device>` (slot, HAL state, process state; no socket, it is derived from the device); `system/time` (clock trust) |
| `datalogger/…` | the datalogger itself, into its own stream (no message) | `datalogger/experiment`, `datalogger/last_commit`, `datalogger/alert/<kind>`, `datalogger/device/<device>` (connected, `last_seq`, `committed_seq`, uncommitted) |

Static configuration is not health: backend, version, `started_at` and
the `SafetyConfig` come once from the HAL's `hal_info`. The datalogger
keeps the newest system state in memory and relays it whether an
experiment is open or not; it never writes it to the database. The
supervisor sends no events (user decision 2026-12-17: the planned
`system` events for a fault, an alert or a reactor process restart are
not built; docs/todos.md, "Process deaths in the experiment's
records"). Device-less records (source `system`, today only the
datalogger's own `records_lost`) are committed with the experiment when
one is open and only relayed when none is.

**Threads:** the dispatchers; the lane `store`; the committer; the
shutdown writer (5.3). The committer copies what it commits out of the
board under the board's lock and never holds that lock while it writes
or syncs, so `event`, `value`, `listen` and the stream never wait for
the flash.

**Another writer in the way.** The manager writes metadata and runs
`query` on the same database. The datalogger's connections use a busy
timeout of 1 s. A commit that still finds the database locked fails; the
committer keeps the records on the board and tries again at the next
interval (the board grows by about 25 records per reactor and minute,
within the byte bound), a commit checkpoint each second; `flush` fails
with `Unavailable` (the manager retries). A long read
elsewhere doesn't block it, but the WAL can't be checkpointed past it
and grows until it ends.

**WAL checkpoints are the datalogger's:** a `PASSIVE` one after its
periodic commits (design.md §5.5), a `TRUNCATE` one at
`close_experiment`, and a `PASSIVE` one at the end of its stop (5.3).
The manager may run one after its own writes if that turns out to be
needed.

### 5.2 The board and the subscription

The board is the datalogger's memory:
* per device, the uncommitted records: events and the history rows
  derived from checkpoints;
* a **window** of committed records, at least two commit intervals;
* per device with a connected reactor, the whole consistent state and
  its last checkpoint, and per connection the updates since that
  connection's last checkpoint;
* the newest system state.

**A subscription is one command, then a one-way stream.** The client
sends `listen {devices: all | [..], after: {device: seq}}` and nothing
more. The datalogger sends stream items until the client closes the
connection, or until it closes it because the client is too slow. No
reply, no request id. The items, in order:

1. **`reset`**, first on every new stream: "everything uncommitted you
   saw before may come again or be replaced". The subscriber drops what
   it holds above each device's committed `seq` (`device_start`, 6.6);
   from then on that committed `seq` is its position for the device,
   the `after` of its next `listen` unless it receives more;
2. **`start`**, once: the datalogger's `incarnation` (random per start);
   then one `device_start` item per reactor device (as built, the
   system, whose only records are the datalogger's own, gets none):
   `first_seq_held`,
   `last_seq`, `committed_seq`, connected or stale, and `covered`
   (whether the board still holds everything above `after`);
3. **the state snapshot**, on every stream, also a re-subscription
   within one incarnation: per device the consistent state and its
   last checkpoint (pending updates are relayed only at their
   connection's checkpoint), and the newest system state;
4. **the backlog**: the records held above `after` (events as `events`
   items, history rows as `history` items), per device in `seq` order;
5. **live items**: what the senders send (`values`, `events`,
   `checkpoint`), with the datalogger's numbers and times added and
   filled into items of its own (4.2), plus what only the datalogger
   knows:

| Item | Content |
|---|---|
| `values` | device, the entries a checkpoint changed in the device's consistent state, relayed at that checkpoint, before its `checkpoint` item; without a device, the system state as it arrives |
| `events` | device, a batch of event records in `seq` order, each with the datalogger's `seq` and times, segment and slot, split between events; without a device, the device-less `system` records (today only the datalogger's own `records_lost`) |
| `checkpoint` | device, `commit`, `sync`, the datalogger's wall and monotonic time of the checkpoint, and the highest `seq` given to the device before it: the values before it are consistent |
| `history` | device, one history row value: the row's `seq`, the checkpoint's times, segment and slot, one variable and its value; relayed as the datalogger derives them at checkpoints, and in the backlog |
| `committed` | device, `committed_seq`: everything up to it is in the database |
| `connection` | device, connected or stale: connected when the device's state starts over (its first connection after the datalogger's start, a restarted reactor), and its connections' full sets and checkpoints follow; stale when none of its connections is open |

**Rules:**
* **The start of a stream** (`reset`, `start`, the snapshot, the
  backlog) is sent with retries: on
  `EAGAIN` the datalogger sleeps 10 ms and sends the same item again,
  and closes the subscription only after 5 s without progress, or when
  the whole start took longer than `START_LIMIT` (10 s; it runs on the
  datalogger's `cq-dispatch-ext`, which also carries `flush`,
  `open_experiment` and `close_experiment`). (Chosen over continuing on
  `EPOLLOUT`, which would need a cursor into a snapshot that changes
  meanwhile.)
* **Too slow:** on `EAGAIN` for a live item the datalogger closes the
  subscription. It never buffers more or waits for a subscriber there.
  The client waits 1 s, then sends `listen` again with the last `seq` it
  got per device. A slow client only sees stale data for a while.
* **No livelock:** the start of a stream waits for the subscriber
  instead of failing, so a snapshot or backlog larger than the buffer
  is delivered as long as the subscriber reads at all; a closed
  subscription costs the client only a re-`listen`, and it keeps what it
  received. The backlog is small anyway: at most the window, about 400
  records or 140 KB for 8 reactors, against a 1 MiB buffer.
* **The window moved past it:** if `covered` is false, the client reads
  that device's records from the database up to `committed_seq`, then
  uses the backlog above it.
* **Reused numbers** (after a datalogger restart, uncommitted numbers
  of the old incarnation are given again) are handled by `reset` alone:
  the subscriber drops its uncommitted items and reloads from the
  committed state. The lost records are marked by a `records_lost`
  event per device after an unclean stop (5.3).
* **Item size:** every item is below `MAX_MESSAGE` (4.2): `events`
  split between events, `values` between entries, a `history` item is
  one value.
* **One-off reads use the same command:** `listen`, read up to the
  backlog's end (`start`'s `last_seq`), close. The manager, as the one
  subscriber, answers its clients' one-off reads from its own
  subscription.

The datalogger encodes each item once for all subscribers.

### 5.3 Stop and restart

**On stop** (SIGTERM or EOF on the supervisor's pipe) the datalogger
commits as much as it can. After a supervisor crash every child learns
of it at the same moment, so the reactors' last events and checkpoints
may still be on their way. The datalogger:
1. commits everything it holds, with each device's consistent state;
2. hands each event batch that still arrives, and each checkpoint's
   history rows and consistent state (a commit checkpoint and the end of
   a connection like any other), to the shutdown writer, which writes
   each in a transaction of its own (up to 64 records; with WAL and
   `synchronous=NORMAL` no fsync each); as built, it commits everything
   read so far in one transaction every 50 ms;
3. when every reactor's connection has reached its end, writes a
   clean-stop mark into the open experiment's database; after 30 s it
   gives up waiting and writes no mark;
4. runs a `PASSIVE` WAL checkpoint (doesn't wait for readers, ignores
   busy) and exits.

**On restart** it reads the current-experiment pointer itself; nobody
reopens anything. An experiment that already has its end (6.2) is not
opened, also while the pointer still names it. With a clean-stop mark
nothing was lost: it removes the mark. Without one its uncommitted
records are lost: for each device with rows in the open experiment it
writes one `records_lost` event, without a count (it doesn't know it),
from the device's last commit (`state_commits`) to its start. Its
counters continue from the highest stored `seq` (5.1). It calls nobody;
the senders notice by themselves:
* a reactor's `cq-dispatch` sees its coordinator's connection close
  (`EPOLLRDHUP`) and wakes the coordinator, which reconnects, trying
  about once a second while the datalogger is down, and sends,
  blocking, its hello, the reactor's whole keyed view in slices, a
  `records_lost` event if it dropped events, then its own update, its
  kept events and a checkpoint (5.1, "Full buffers"). Every other thread
  sees EOF at its next send and reconnects with its own full state the
  same way; an idle one stays unconnected until then;
* the supervisor does the same with the system state (`value`),
  without a checkpoint (it isn't stored).

After the device's state starts over (the datalogger's start, a
restarted reactor) the datalogger writes nothing to `state` for it
until the coordinator's first checkpoint, which holds the whole keyed
view (5.1), so a thread that reconnected earlier never has a partial
state written. `flush` answers per device: committed, or no consistent
state; it doesn't wait for a checkpoint. The manager doesn't retry: it reads the stored state,
which is consistent. A device being resumed has crashed and can't send
a checkpoint anyway; its last consistent state was committed at the
ends of its connections, unless the datalogger was down then. While the
datalogger is down nobody sees live state or health; the manager
reports it down (`Datalogger {up: false}`, 6.6). Joins never depend on
the datalogger, except the `flush` before a resume (6.4).

Accepted: the datalogger is a single point of data loss, up to one
commit interval of all reactors (collector proposal §6.2).

## 6. The manager

### 6.1 Interface

`chibio-manager` serves generated tarpc services (4.7) on its own tokio
runtime:
* `control.json.sock`: its own calls (6.6) and the supervisor's calls it
  forwards on demand (`rescan`, `restart_reactor`, time, `reset_*`).
  Health and the reactor list are keyed state in the stream (5.1);
* `hal.json.sock`: the HAL, without `health` (the supervisor's only);
* `reactors.json.sock`: every reactor, with the device as an extra first
  argument, so there is no socket per reactor and no client needs the
  reactor list to open one.

Its own cq listener, `manager.sock`, takes only the supervisor's presence
notices (6.4), which its dispatcher hands to the tokio runtime, and the
supervisor's `ping` (`Inline`, answered by the dispatcher), so the
supervisor can detect a hung manager (4.5).

Forwarded calls go over a `CqMux` to the target's `.ext.sock`, with the
caller's absolute deadline. Which reactors exist the manager learns from
the presence notices; it polls nothing. The reactors' lifecycle calls
(`join`, `resume`, `run`, `stop`, `lifecycle_state`) are not exposed:
only the manager drives a reactor's lifecycle.

* **Where it runs.** The supervisor starts it as a non-RT child. While it
  is down the outside is cut off and no experiment can be created, ended
  or resumed; running reactors go on.
* **Load limits.** It runs in the web's scheduling class (nice,
  autogroup), so outside load is held back before it reaches the stack.
  Towards the stack it allows at most 30 requests in flight per target, so
  outside calls never fill a cq buffer. tarpc's 32 in flight per
  connection applies between the web and the manager, so the web keeps
  its guards (`backend.rs`). Long polls count against these limits.
* **The urgent lane.** Switch-offs (class `safety`, and the reactor's
  stops and session releases, as marked in rpc-methods.md) bypass the
  limits and use their own cq connection per target, so they never wait
  behind a full ordinary connection. Ordinary and urgent calls are
  therefore not ordered against each other (4.8).

### 6.2 The experiment lifecycle

The current-experiment pointer (a file in the data root) is written only
by the manager. The experiment database holds a `members` table: per
chosen device, the scripts of its first start (names, paths, hashes,
which to activate). A device stays a member until the experiment ends;
there is no leave.

**Create**, in this order:
1. build the experiment in a temporary folder: the database, the copy of
   the library in `scripts/` (6.3), the `members` table; sync the folder
   and rename it into place;
2. set the current-experiment pointer. From here on the experiment
   exists; the remaining steps are what the manager does at every start;
3. `open_experiment` at the datalogger;
4. join the chosen devices whose reactors are present (6.4); the others
   join when their reactor appears.

`create_experiment` answers after step 3; if `open_experiment` fails,
the create fails and the pointer is cleared again (the folder is left
half-created, for the user to delete). The joins run in the
background, their errors in each reactor's status and the device's join
status (6.4).

**Add** (`add_device`), at any time while the experiment runs: a new
`members` row, then the join as for a late device. A device that is
already a member is refused (`InvalidState`). A device's reactor is
stopped only at the end.

**End**, in this order:
1. write an "ending" mark into the database; from now on no reactor is
   joined to this experiment;
2. `stop` the reactor of every member, and of every other device present
   (each sends its final values and a commit checkpoint with `sync`). A
   device whose `stop` fails gets `restart_reactor` (the supervisor's),
   which brings it back `idle`; if that fails too, or the reactor can't
   be reached, it is logged and its next join sequence stops it (it runs
   an experiment that is no longer current). The end goes on;
3. `flush` at the datalogger, so those final states are committed. A
   `flush` answered `Unavailable` (database busy, datalogger down or
   stopping) is sent again each second until the call's deadline; if it
   still fails, `end_experiment` fails with that error and leaves a
   half-ended experiment (below);
4. write the end;
5. `close_experiment`: the datalogger commits, runs its `TRUNCATE` WAL
   checkpoint and closes the database. A datalogger that restarts after
   step 4 sees the end and doesn't reopen the experiment;
6. clear the current-experiment pointer.

**Half-created and half-ended experiments.** If the manager dies in the
middle, it finds the remains at its next start and whenever a client
lists experiments:
* *half-created:* a temporary folder, or an experiment folder in place,
  without an end, that isn't current;
* *half-ended:* an experiment with the "ending" mark and no end, or with
  an end that is still current.

`experiments()` marks them, and the user decides:
* a half-created experiment is deleted (`delete_experiment`);
* a half-ended one is still current: `end_experiment` again runs the
  remaining steps of the end, all repeatable. It holds data, so it can
  only be ended, then deleted normally.

Nothing is repaired automatically. Reactors still running a half-ended
experiment go on until the user ends it.

### 6.3 Scripts

**Copied into the experiment.** At creation the manager copies the whole
script library into `<experiment>/scripts/` (paths kept, files and
directories synced), parses each copy with `chibio-script` and records
in the new database, in the same creation step, each file's path,
SHA-256 and declarations (`ScriptInfo`, or the load error). The source
text is never stored in the database. Scripts added to the library later
are not available to a running experiment.

**Paths and hashes, never text.** Scripts never travel over the command
queue. A reactor is told scripts by name, path in the experiment's copy
and SHA-256 (in `join`); the run configuration (`run/config/<script>`
keys, sent by the reactor at its first start) holds the same.
`chibioctl` names library paths; there is no inline script source.

**The hash rule: running fails hard; documentation never fails.**
* A `join` whose script file is missing or doesn't match its hash is
  refused, at a first start as at a resume (the copy might be
  truncated). The reactor stays `idle`, shows the error in its status and
  log, and the manager doesn't retry that join on its own.
* Queries for the UI and the export never fail on it. Their script
  declarations were extracted at creation. Every query that hands out a
  script's text (the export, `experiment_scripts` with sources) puts one
  warning comment line at the top of a copy whose hash differs; a missing
  file in the export becomes a file with only such a comment.

The hash is for paranoia: it should never mismatch.

**`chibio-script`.** The Rhai engine and the loader of a script's top
level, without the reactor's runtime, adapters or HAL. The reactor runs
scripts with it; the manager parses with it; the supervisor doesn't link
it. Declarations (title, description, standard flag, `needs`, `owns`,
variables) need a compile, and the set-up page needs them before an
experiment exists, to show which scripts conflict.

**The script calls** (system-wide and per-experiment settings kept
apart):
* `sysconfig()`: `data_root`, `library_root` and the library as paths
  under it, the system scripts first. Nothing per experiment.
* `scripts()`: the library's scripts, each parsed on every call. No
  persistent cache (invalidating one is hard); an in-process cache
  keyed by modification time is allowed.
* `experiment_config(experiment)`: its folder, database, `scripts_dir`,
  and each copy's path and hash.
* `experiment_scripts(experiment, include_sources)`: the declarations
  stored at creation; with `include_sources`, each copy's text, checked
  against its hash. A tarpc call to outside clients, so no size limit.
* `validate_config`: the manager checks a reactor's set of scripts with
  `chibio-script`, against the library before creation and against the
  experiment's copy with its hashes after. It is pure script analysis
  and needs no reactor.

The export (zip) contains the scripts the database recorded at the
creation, from the copy and with the hash rule's warnings (as
`experiment_scripts` with sources hands them out). Another file in the
copy's folder was not part of the copy: it is not the experiment's, and
not exported (final review D33).

### 6.4 Joining and resuming the reactors

**Presence.** The supervisor tells the manager when a reactor process
starts, restarts or ends: `reactor_presence(device, present | gone)`,
one-way, no process number. On the manager's start it sends the
supervisor `presence_ping`, repeated each second until the send goes
through; the supervisor answers by sending every reactor's presence once
more. That covers notices lost while the manager was down. Presence goes
directly from the supervisor, so joins never depend on the datalogger's
subscription.

**On every `present` notice** the manager asks the reactor its
`lifecycle_state` and acts on what it says:
* `idle`, and the device is a member of the current experiment (not
  ending): `flush`, read, `join`, the resume chunks,
  `run`;
* `loaded`: `stop`, then as for `idle` (a manager that died during a
  resume leaves a reactor here);
* `running` the current experiment: nothing; the manager keeps the
  generation for later messages;
* `running` an experiment that is neither current nor half-ended:
  `stop`;
* `idle` otherwise: nothing.

The manager acts on the reactor's answer, not on the notice, so repeated
notices are harmless. It runs one such sequence per device at a time; a
notice arriving meanwhile makes it ask again afterwards. Each message is
answered before the next is sent. When a message fails (timeout,
refused, connection lost, a `flush` refused while the datalogger is
down) it asks the state again after a back-off and acts on that: 1 s,
doubling up to 60 s, reset by a success or a new notice; no limit on
the attempts. The back-off and the last failure are shown in the
device's join status (the manager's, next to the reactor's `status/`
keys; 14). A join refused for a script error waits for the next notice
instead. On `gone` it stops working on that device.

**The resume state.** Before it reads, the manager asks the datalogger
to `flush`; that also commits the crashed process's last (commit)
checkpoint, read off its connections first. Then it reads the device's
rows of the `state` table (the `var/`, `script/` and `run/` keys; not
`status/`) and sends them as resume chunks (8): plain slices of entries,
in key order, each below `MAX_MESSAGE`, split only between entries. If
the stored `run/time_base` names another boot than the current one, it
adds `run/continue_exp`, the experiment time to continue from, from the
datalogger's stamps of the device's last committed checkpoint (in
`state_commits`): that experiment time plus the wall-clock time since
its wall time if the clock is trusted now (asked with the supervisor's
`time_status`, a direct call) and the stamp wasn't tentative; else that
experiment time, the downtime counting as 0. A reactor crash loses only
the updates after its last checkpoint (5.1); a datalogger crash at most
one commit interval, and a script deactivated after the last commit is
active again. If the datalogger is down the `flush` fails; the manager
retries with its back-off and the reactor stays `idle`.

**After `run` the manager doesn't `flush`.** `run` doesn't depend on the
datalogger: the reactor sends its state with a commit checkpoint (with
`sync` at a first start) and runs. If that state never reaches the disk
(the datalogger down or busy), it is lost like any uncommitted interval,
and the next resume's `flush` and read start from what is stored
(nothing stored: a first start again).

**A late device** joins when its reactor appears; without stored state
it is a first start.

Accepted: a crashed reactor stays `idle` until the manager rejoins it; a
badly broken manager resumes nothing, after a reactor crash or a
supervisor restart. Running reactors go on without it.

### 6.5 The database

**Two writers on the experiment database:** the datalogger (records,
the `state` table) and the manager (creation, notes, names, `members`,
the ending mark, the end; and `query`). SQLite serialises them. The
manager's own writes are short single-row transactions; what a longer
one does to the datalogger is in 5.1. History and records reads go
through `chibio-store-read` and the reader rules of design.md §7.11.

**`query(experiment, sql, params) -> {columns, rows}`**, an expert
interface, `chibioctl db query` (the device's `sqlite3` is too old for
the databases). It runs the SQL as given, read-write, on the blocking
pool with its own connection per call, with no limits and no safeguards;
careful use is up to whoever runs it. A long write makes the
datalogger's commits fail busy; a long read grows the WAL. The web
doesn't use it. Its help text and the docs say so.

### 6.6 Client calls and live data

The client calls are listed in rpc-methods.md (manager, "Its tarpc API
to clients"): lifecycle (`create_experiment`, `end_experiment`,
`add_device`, `delete_experiment`,
`set_notes`, `set_name`), queries (`sysconfig`, `scripts`,
`experiment_scripts`, `experiment_config`, `validate_config`,
`experiments`, `experiment`, `current_experiment`, `experiment_state`,
`state`, `history`, `records`, `export`, `watch_next`, `query`) and the
forwarded calls.

**The live state is the manager's.** The manager keeps per device a
consistent state, built from its subscription alone: on (re)subscribing
it gets the consistent states the datalogger holds, then the changes.
The datalogger relays a device's `values` only at a checkpoint, already
resolved (5.2), so the manager holds them as pending and merges them in
at the `checkpoint` item that follows. A `connection` item (connected)
drops the device's state; the following checkpoints rebuild it.
A `gone` presence notice drops the device's live state. A `reset` item
(5.2) makes it drop every uncommitted item of its window and start a new
epoch, so every client gets `reload` (below). **Clients only ever see
consistent states**: live updates appear at checkpoints, at most
`CHECKPOINT_DELAY` late. The database is for resume and history, not for
the live state.

**`state(device, prefix) -> Vec<Entry>`** answers a consistent snapshot
of the device's keys under `prefix` (`var/`, `script/<script>/`, `""` for
all), metadata included; with no device, the system state, health
included (`hal/`, `system/`, `datalogger/`). It is the only call for
current values; the reactor serves none. Accepted: while the datalogger
is down, clients see no current state, as for everything else live.

**`history` is paged:** each answer holds at most one page (a number of
points) and a cursor for the next. All pages of one query share the
first page's bucket grid and `last_seq` (the datalogger's numbers), so
they join without overlap and `watch_next` continues after that
`last_seq`. A variable has a row only where it changed (5.1), so
`history` fills forward: a bucket without a row carries the last value
before it, and the first page starts from the last row before its range.
The CSV export fills forward the same way.

**Live data: `watch_next(cursor, filter, max_wait) -> {items, cursor} |
reload`**, a long poll, since tarpc has no server-side streams. The
manager is the datalogger's one subscriber and keeps a window of recent
items (event records, history rows, committed, connection, system, and
one `state` item per checkpoint: the checkpoint's `seq` (the highest
number before it) and times and the device's entries changed by it,
removed keys without a value), plus the presence notices and whether its
subscription is up (`Datalogger {up}`). It holds nothing per client.
* *The filter:* a set of (device, key prefix); empty means everything.
  `state` items are cut to the entries under a prefix of their device;
  records, history rows, committed and connection items pass for a
  device in the filter; system, presence and datalogger items always
  pass. The prefix is the only filter kind for now.
* *A fresh cursor* first gets the consistent state under the filter,
  metadata included, then the items after it, so a client needs no
  separate `state` call to start watching.
* *The cursor:* per device the last `seq` delivered (the datalogger's
  numbers); a counter over the window's items; the manager's epoch
  (random per start and new at every `reset`). It continues where
  `history` or the last batch ended, so committed and live data are
  joined in one place.
* *Reload:* a cursor older than the window, or with another epoch, gets
  `reload` with each device's committed `seq`: the client drops what it
  holds above it, reads `history` from there and starts again with a
  fresh cursor. This is the only handling of numbers given again after
  a datalogger restart.
* *`max_wait`* is at most 10 s, well below the call's deadline, so an
  empty poll ends with an answer, not a timeout.

## 7. The supervisor

The supervisor starts, stops and watches the processes (HAL, reactors,
datalogger, manager), as design.md §5.2 describes (back-off, liveness
polls, `force_release` before a reactor respawn), and keeps the clock
trust. It holds no experiment state. It starts a reactor process for
every present device. It never calls the manager and never waits on it.
Nobody polls it: it publishes the system state, health included (5.1),
and serves only the few calls the manager forwards (`rescan`,
`restart_reactor`, time, `reset_*`).

**Presence notices** (`sup-presence`): at every start, restart and end of
a reactor process, one-way and non-blocking. If a send fails (manager
down, `EAGAIN`) it tries again about once a second until it goes
through. Only the newest state per device matters, so pending notices
are coalesced. One thread on one connection, so they arrive in order. On
`presence_ping` it sends every reactor's presence once more, with the
same retry.

**System state**: `value` and `event` to the datalogger (5.1), without
a device and without checkpoints, like a reactor's (5.1, "Full
buffers"): each publishing thread sends its values (with their
versions) and events directly, non-blocking, on its own connection
(`supervisor/<thread>`), with no lock; a thread whose connection is
down reconnects at its next send and sends its own keys blocking, then
its own update and its queued events. The thread that watches the
processes sends the whole system state instead, and the supervisor's
`cq-dispatch` wakes it when its connection closes, as a reactor's
coordinator (5.1). A live send that hits `EAGAIN` is lost and closes
that connection; that thread's next send reconnects with its full
state.

**Children die with it**, also outside systemd, through a pipe.
(`PR_SET_PDEATHSIG` doesn't fit: it fires when the *thread* that started
the child exits, and the supervisor starts children from several
threads.)
* The supervisor creates the pipe once at start with `pipe2(O_CLOEXEC)`
  and keeps the write end, which no child inherits.
* For each child it `dup2`s the read end onto fd 3 just before `exec`
  and passes `--parent-pipe 3`; every other fd is `CLOEXEC`.
* In the child a small thread of its own blocks in `poll` on that fd,
  independent of the dispatcher (which may be what hangs). On EOF it
  starts the same shutdown as SIGTERM; the HAL switches all outputs off
  first.
* A hung child that ignores the EOF is bounded by the unit's stop
  timeout, then SIGKILL. For the HAL a SIGKILL stops the watchdog pin, so
  the reactors lose power.

The web is not a child and has no pipe watcher.

**The unit** uses `KillMode=mixed`: SIGTERM to the supervisor only,
SIGKILL to whatever is left in the control group after `TimeoutStopSec`.
It starts the children in the order HAL, datalogger, reactors (one per
present device), manager; nothing waits on a later one, since presence
notices and the senders' connections are retried. On SIGTERM it stops
them in the reverse order: the manager; the reactors (each sends its
final values and a commit checkpoint); the datalogger; the HAL (all-off,
watchdog low). Then it exits.

**A supervisor death restarts the whole stack.** The children shut down
through the pipe; outside systemd the new supervisor first terminates
the holders of the stack's lock files. The new supervisor starts every
process afresh; the new manager's ping brings every reactor's presence,
and it joins and resumes them from their stored state. Because the HAL
stops too, the watchdog pin stops toggling: a supervisor death is a
power cycle of all reactors, followed by boot-wait, scan and
re-initialisation, and the stirrer goes through its spin-up again.
Accepted: a crash of the small supervisor is not expected, the cut
lasts seconds, and after something that odd a harder reset is welcome.
This is the one deliberate exception to "no new power cuts".

## 8. The reactor

**States:**

```
idle ──join──► loaded ──resume × 0..n──► loaded ──run──► running
 ▲                │                                         │
 └──── stop ──────┴──────────────── stop ───────────────────┘
```

* **`idle`**: no experiment; manual control is allowed. A new reactor
  process starts here.
* **`loaded`**: a join was accepted: scripts checked and compiled,
  nothing runs, no output driven, manual control refused. It takes
  resume chunks.
* **`running`**: the scripts run; manual control of the resources no
  active script owns. `join` and `resume` are refused.

**The messages**, all from the manager on the `lifecycle` lane, each
answered before the next (details and refusals in rpc-methods.md):
* **`join(experiment, generation, scripts, activate)`**, in `idle`: first
  ends every manual session; then reads each script from the
  experiment's copy, checks its hash and compiles the set. A missing
  file, a hash mismatch or a compile error refuses it and the reactor
  stays `idle` (6.3). `generation` is a random 64-bit number per join,
  so it never repeats across manager restarts. It fits one message
  (4.2).
* **`resume(experiment, generation, index, entries)`**, in `loaded`: one
  chunk of the stored state, a plain slice of its entries, at least one,
  below `MAX_MESSAGE`. The reactor applies nothing before `run`.
* **`run(experiment, generation, chunks)`**, in `loaded`: refused,
  staying `loaded`, unless every chunk from 0 to `chunks - 1` arrived
  exactly once; the manager then sends `stop` and starts over. With
  `chunks = 0` it is a first start: the `lifecycle` lane sends the
  reactor's state on its connection, the run
  configuration (`run/config/<script>` keys), `run/experiment`,
  `run/generation` and a new time base, then a checkpoint with `commit`
  and `sync`; then the scripts to activate start. Otherwise it restores
  from the keyed map of all chunks (active scripts, their fields,
  timers, last runs, variables, the run configuration),
  sets `run/experiment`, `run/generation` and its time base (below), and
  sends its state and a commit checkpoint. `run` neither waits for nor
  depends on the datalogger (6.4).
* **`stop(experiment, generation)`**, from any state, in this order:
  every script thread shut down, manual sessions ended, leases released
  (outputs off); its last values and events sent, then a checkpoint
  with `commit` and `sync`; only then `run/experiment`, `run/generation`
  and the rest of the run state removed, and the idle state follows
  (relayed, never written, 5.1); `idle`. In `idle` it answers `Ok`.
* **`lifecycle_state()`**, `Inline` (a snapshot under a leaf lock, never
  the lifecycle lock): phase, experiment, generation. It is a direct
  call, not a streamed value: the manager needs the phase current for
  its join decisions.

**The generation check.** Every message but `lifecycle_state` carries
the experiment and the generation; one that doesn't match what the
reactor holds is refused, so a delayed message from an earlier join, or
from a manager before its restart, can't act.

**Experiment time** is the reactor's `now()` and the time of its timers,
on `CLOCK_MONOTONIC`; the reactor has no wall clock and no clock trust
(scripts get `now()` only, controlscripts.md 5.1). A first start sets
`run/time_base` to experiment time 0 at the current monotonic instant
and boot, segment 0. A resume within the same boot (the stored base
names the current boot ID) keeps the stored base, so experiment time
continues exactly across a reactor restart. A resume after a reboot
starts a new segment (`run/segment` plus one) with a new base at the
experiment time the manager gives in `run/continue_exp` (6.4).

**One keyed view, own structures.** The runtime keeps its own
structures (the variable store, each script's state committed per
handler run, the timers, the pending items); there is no internal merge
of them. It exposes them, all but the pending items, as one keyed
view (5.1) for publishing and `set_value`, and restores from one keyed map at `run`. Its status is
published as `status/…` keys, one key per part (per script where it
lists scripts).

**Bounds** (4.2). A value is refused where it is set: `set_value` and
`manual_set` refuse one over `MAX_VALUE_BYTES` (`InvalidArgument`), and
a script that writes one gets a script error; a script that needs more
memory splits it over several fields. Keys over `MAX_KEY_BYTES`,
metadata texts over `MAX_META_TEXT`, and more than
`MAX_KEYS_PER_SCRIPT` keys or `MAX_PENDING_PER_SCRIPT` pending items are
script errors (load errors for declared keys). Timers, last runs and
status parts are one key each and small by their shape. So chunks and
`value` slices split only between entries and always hold at least one.

**Pending items are memory only.** Pending one-shots (`on(after(..))`,
`emit_after`) and queued events live only in the reactor's memory: they
are not keys, not sent and not resumed, so a restart of the reactor
process (and so every resume) loses them (controlscripts.md 3.3). After
a reboot or a datalogger crash the state rolls back to the last commit
anyway, so scripts must cope with lost links regardless; every chain
starts at a periodic `every` tick and is finite (controlscripts.md
3.5). The timers' state (`run/timer/…`, `run/last_run/…`) stays keyed
and resumed, so timers keep their schedule.

An `emit`, `emit_after` or
`on(after(..))` that would exceed `MAX_PENDING_PER_SCRIPT` for any
script is a script error of the run that calls it; an event without a
run (a `done` event, a user's button) is then dropped with a warning in
the log. Completions of timed actions and measurement results are not
delivered after a restart either.

**Publishing.** The reactor streams every key that changed (variables,
script fields, the run part, the status), whatever its `record` flag,
each entry with the store's version of its write, with checkpoints and
commit checkpoints as 5.1 describes; the history rows are derived by
the datalogger. Its `event` messages carry event records only. It never
waits for the datalogger: each thread sends its own updates and
checkpoints directly and non-blocking on its own connection, without a
lock, except the rare full state after its (re)connect, which only
that thread sends blocking (5.1, "Full buffers"). Certainty, where
needed, is the manager's `flush`. Unsent events are kept per thread up
to their cap (5.1, `event`); values need no buffer, since the next
connection sends the full state. A datalogger restart is handled as in
5.3.

**No database.** The reactor links no SQLite and never opens the
database, not even read-only. It gets script paths and hashes in `join`,
the stored state in `resume`, and asks the datalogger for nothing.

**Its last messages** at shutdown: each thread sends its final events
and values and a checkpoint, and its connection closes as it ends;
then the shutdown thread sends a commit checkpoint on its own
connection, which covers the others (5.1). If
the datalogger is already stopping, its drain handles them like any
other (5.3).

## 9. The web and `chibioctl`

### 9.1 The web

* **Only through the manager**, over the generated tarpc client; the
  HTTP routes and the SSE events to the browser (`reactor`, `vars`,
  `values`, `updates`, `gone`) keep their shape. It links neither SQLite
  nor the command queue.
* **History and records** come from the manager's `history` (paged) and
  `records`.
* **The live thread** is created when the first SSE client connects and
  ends 30 s after the last one leaves (a page reload doesn't restart it).
  It runs a loop of `watch_next` long polls, turns the items into SSE
  events once for all browsers, and hands them to a tokio broadcast.
  Health and the reactor list arrive as `system` items (keyed state).
* **Manual sessions:** the keep-alive every 3 s goes through the
  manager's urgent lane.
* **Its own process:** `chibiosq-web.service`, not a child of the
  supervisor. Non-RT. When the manager is down it shows that and
  retries.

### 9.2 `chibioctl`

`chibioctl` talks only to the manager: `history` (paged), `records`,
`updates`; `watch` (a loop of `watch_next`); `db query` (6.5);
`cq-decode` (MessagePack to JSON, for captures). When the manager is
down it can't reach the stack; there is no `--direct` mode.
`chibio-hal-client` talks to the HAL over cq, for diagnosis.

**Offline mode.** `export`, `db query`, `experiments`,
`experiment_state`, `history` and `records` work without the stack, for
example after a crash or on a copied data folder. `chibioctl --offline
<command>` runs `chibio-manager --offline <command> --data-dir …`, found
next to `chibioctl`, and passes its output on. The one-shot does the
work with the manager's own code and exits; it serves nothing. It
refuses to run while the manager's lock file is held, so a running stack
never gets a third writer this way. This keeps `chibioctl` free of SQLite
and Rhai and gives offline and online use one implementation. Without
`chibio-manager` on the machine there is no offline mode.

## 10. Real-time priorities

The supervisor, the HAL and the reactors run real time; the datalogger,
the manager, the web and `chibioctl` don't. The details follow the
priorities report (§6, §8), coordinated with its owner. Rules:
* **one priority per process** (since WP14b): every RT thread of the HAL
  at the HAL's priority, the supervisor's below it, the reactors' below
  that; `cq-dispatch-ext` and the other helper threads at normal
  priority. So the HAL (its intake, `hal-safety`, the watchdog) can't be
  starved by a reactor, nor the supervisor's monitoring by a reactor.
  Within a process the threads share the priority: under `SCHED_FIFO` a
  thread that runs keeps the CPU until it blocks. Our threads block
  after short pieces of work, a script thread after at most 50 ms (the
  throttle below), well inside every deadline of the process (the
  watchdog's drop-out 1.5 s, `ping` and lease times of seconds). A split
  inside a process would need a scenario where such a delay causes a
  real failure; none is known (WP14b checked the HAL's watchdog and
  safety threads and the reactor's dispatcher against its scripts). The
  one exception is a reactor's `lifecycle` lane, at normal priority
  (next rule);
* **user code runs in two places only:** a script thread (real time,
  throttled outside locks) or a reactor's `lifecycle` lane at normal
  priority (`join`/`load` compile the scripts and run their top levels,
  `activate_script` the activation check; also `resume`, `run`, `stop`
  and the deactivations). Nothing in the lane is time-critical, safety
  rests on the HAL's leases and TTLs, and legacy ran everything at
  normal priority; at normal priority the kernel doesn't count the work
  against the limit, so a big script can't run into it. Every other RT
  thread runs our own code;
* **every RT process runs under a real-time limit**: before any thread
  goes RT the process sets `RLIMIT_RTTIME`, the CPU time a thread may
  use at RT priority without blocking. The kernel resets a thread's
  counter only when it wakes and is queued as an RT thread; it doesn't
  grow while the thread is `SCHED_OTHER`. At the soft limit the kernel
  sends `SIGXCPU` and raises the soft limit by 1 s; at the hard limit it
  sends `SIGKILL`.
  - **The HAL and the supervisor:** soft = hard = 1 s, no `SIGXCPU`
    handler: an RT thread that runs 1 s without blocking kills the
    process. A spin in our code is a bug, and a crash is the tested
    recovery: a killed HAL stops the watchdog (the reactors lose power)
    and is restarted like any HAL crash; a killed supervisor takes the
    stack down (7).
  - **A reactor:** the same 1 s hard limit for every RT thread (the
    supervisor restarts the reactor with its back-off, the manager joins
    and resumes it from its stored state), and a soft limit of 50 ms for
    the scripts. Its `SIGXCPU` handler (async-signal-safe: raw syscalls,
    atomics, a const thread-local) sets the soft limit back and, on a
    script thread, sets the thread's "over budget" flag; on any other
    thread it does nothing more, so that thread runs on into the hard
    limit. The script's Rhai progress callback, which runs between two
    operations when no host lock is held, clears the flag, sleeps 1 s,
    counts the pause in the script's status (`rt_throttles`) and logs it
    (a warning with the script's name and the count). The thread stays
    `SCHED_FIFO` and wakes with a fresh counter, so a script stuck in a
    loop gets about 5 % of the CPU, until its run's deadline (10 s) ends
    it; the operation limit and the 30 s wedge monitor are unchanged. A
    script spinning inside a native call never reaches the callback and
    is killed at 1 s, like our own code.
  - The supervisor's "… exited (…)" line names the real-time limit (1 s
    without blocking) as a possible cause when a child dies by
    `SIGKILL` or `SIGXCPU`.
* **the allocator is mimalloc** in every binary (since WP14b). The libc
  of the device build (Zig 0.17's) allocates through
  `std.heap.SmpAllocator`, whose per-CPU slot lock is a flag retried in a
  loop without sleeping. On the one CPU, an RT thread that preempted a
  lower thread holding the slot spun on it for ever: seen three times on
  the device (`hal-safety` spinning in `EventHub::expire`, the watchdog
  starved, the reactors' power cut). mimalloc allocates from
  thread-local heaps, frees across threads lock-free, and its few locks
  (arenas, abandoned pages) are `pthread` mutexes, i.e. futexes: a
  waiter sleeps and the holder runs. A priority-inheriting lock around
  the old allocator was rejected. Bounded allocation time is not needed
  (no hard real time). Built without transparent huge pages (`no_thp`):
  with them a host with THP on `madvise` showed several MB more RSS per
  process; without, about 1–2 MB more than glibc's malloc on the host
  (WP14b). C code (SQLite in the datalogger and manager)
  still calls the libc allocator; those processes are not RT;
* **no allocation in the steady state of the HAL's and the supervisor's
  loops** where that is straightforward (since WP14b): `hal-safety`
  and `hal-watchdog` allocate nothing while nothing is due (a test
  counts it), and the supervisor's monitoring loops allocate nothing
  per tick. Work allocates (a safety pass queued, a long poll answered,
  a liveness call made), and so do errors; the reactors allocate freely
  (scripts). This is defence in depth, not a guarantee: with mimalloc
  and the limit an allocation can't livelock;
* the supervisor judges the non-RT children by their exit or a much
  longer liveness timeout (4.5);
* **no priority inversion on the control path:** RT processes wait only
  on RT processes there, and every RT process logs through the
  non-blocking `tracing` writer, which drops lines (and counts them) when
  its buffer is full. Everything the reactor sends to the non-RT
  datalogger is one-way, commit checkpoints included. Script threads,
  the coordinator and the lanes make only non-blocking sends, each on
  its own connection, with no lock on the send path, so no thread ever
  waits for another's send. The one blocking send is a thread's own
  full state after its (re)connect, on its own connection (5.1, "Full
  buffers"): only that thread waits for the datalogger to read. That
  short wait is accepted: the full state normally fits into the socket
  buffer at once, and a blocked thread yields the CPU to the
  datalogger;
* the kernel's RT throttle (`sched_rt_runtime_us`) stays, so sshd and the
  way out stay alive.

**As implemented (WP14, WP14b).** `chibio_cq::rt` (the table in
`rt::prio`), `SCHED_FIFO`:

| process | priority | its RT threads |
|---|---|---|
| HAL | 40 | `hal-safety`, `hal-watchdog`, `hal-exec-*`, `hal-maint`, `cq-dispatch`, main (shutdown: all-off) |
| supervisor | 35 | `cq-dispatch`, `sup-hal`, `sup-datalogger`, `sup-manager`, `sup-scan`, `sup-presence`, `sup-r-*` |
| reactor | 30 | `cq-dispatch`, `adapters`, `coordinator`, lanes `api`, `measure`, `measure:*`, `script-completions`, `script-monitor`, `script:*`, `shutdown`, `release` |

All below the kernel's interrupt threads (50). The limit in all three
(`rt::init_realtime`, early in `main`): `rt::Budget::KILL` (soft = hard
= 1 s, no handler) in the HAL and the supervisor, `rt::Budget::THROTTLE`
(soft 50 ms with the throttle handler, hard 1 s) in a reactor. Every
`cq-dispatch-ext`, the supervisor's `api` lane, a reactor's `lifecycle`
lane, `sup-publish`, `sup-time`, the log writer and the pipe watcher
run `SCHED_OTHER` nice 0; the datalogger
and the manager are `SCHED_OTHER` nice 0 in sessions (autogroups) of
their own. Real-time threads use `SCHED_RESET_ON_FORK`, so nothing
inherits a real-time priority. `CHIBIO_RT=off` turns it all off;
without the permission (an unprivileged process) the refusal is logged
once and the process runs on at normal priority. A script thread
attaches its throttle record (`rt::attach`); the progress callback calls
`rt::throttle_point` (through `ScriptEnv::throttle`). mimalloc is the global
allocator of every binary that links `chibio-cq` (all of the stack's,
their tests and tools), from that crate (feature `mimalloc`, on by
default; `--no-default-features` for the system allocator). Device
test: `chibio-cq/tests/alloc_livelock.rs` (a FIFO thread allocating
every millisecond next to a busy `SCHED_OTHER` allocator on one CPU).

## 11. Failure modes and recovery

| What fails | What happens | Recovery |
|---|---|---|
| a reactor process dies | its leases are force-released (outputs off) | the supervisor restarts it and sends a presence notice; the manager flushes, joins and resumes it from its stored state; the datalogger's numbers continue for the device. The ends of its connections commit its last consistent state; lost: only each thread's updates after its last checkpoint. The restarted process's hello starts the device's state over |
| a reactor's dispatcher hangs | `ping` times out | the supervisor restarts it (design.md §5.2), then as above |
| a script spins at RT priority | paused for 1 s after each 50 ms without a wait (soft `RLIMIT_RTTIME`), at its next Rhai operation; counted in its status | its run's deadline ends the loop; a spin inside a native call is killed like the next row |
| any other RT thread spins (our code: a bug) | the kernel kills the process at 1 s without blocking (hard `RLIMIT_RTTIME`) | the process is restarted (a reactor: restart, join, resume) |
| a reactor dies while `loaded` or mid-resume | — | restarted `idle`; joined and resumed afresh |
| the HAL dies or hangs | outputs off through the watchdog and lease expiry | the supervisor restarts it; the reactors recover as for any HAL restart |
| the supervisor dies | every child shuts down through the pipe; the HAL switches off and the reactors lose power (accepted, 7) | the whole stack restarts; the manager's ping brings the presence; every member reactor resumes from its stored state |
| the manager dies or hangs | outside cut off; no create, end or resume; running reactors go on | the supervisor restarts it (non-RT: by exit or the long timeout of its `ping`); its ping brings the presence; `running` reactors are left alone, a `loaded` one gets `stop` and a fresh join; half-created or half-ended experiments are marked (delete, or end again) |
| a reactor restarts while the manager is down | it stays `idle` (accepted) | the notice is retried each second; joined after the manager's start |
| the datalogger dies | its uncommitted records and states are lost (at most one commit interval), marked at its restart by a `records_lost` event per device, without a count; no live system state; commit checkpoints lost like any item; `run` and `stop` go on; resumes and ends wait (`flush` retried); the reactors keep unsent events up to their cap | the supervisor restarts it; it reads the pointer itself; its stream starts with `reset`, and the manager's clients reload; each reactor's coordinator (and the supervisor's process watcher) is woken by `cq-dispatch` on its connection's `EPOLLRDHUP`, reconnects (about once a second while the datalogger is down) and re-sends the whole keyed view blocking, then a checkpoint; other threads reconnect with their own keys at their next send; the manager's live state for a device is rebuilt from its checkpoints; nothing stored for a device before its coordinator's first checkpoint, `flush` reports it and the manager resumes from what is stored |
| a reactor's live send hits `EAGAIN` (the datalogger far behind), or the datalogger is down | the send is lost and that thread's connection closed; values not queued (the next full state carries them), events kept up to their cap, new ones beyond it dropped and counted | that thread's next send reconnects (at most about once a second; a failed connect is a quick error) and sends a `records_lost` event with the count if it dropped any, its full state with its kept removals (blocking), its own update, its kept events, then a checkpoint; the reactor's other threads go on sending on their own connections |
| the datalogger's queue (held and uncommitted items) reaches its byte bound (database busy for long, or not writable) | as built (2026-12-17): it keeps reading the senders; `datalogger/alert/queue_full` set; new events and history rows are dropped and counted, held values of a connection replace each other, keyed values are kept; the stack keeps running, the records of that time are lost | the next commit that succeeds carries a `records_lost` event per device with the counts |
| a commit can't be made (disk full, I/O error) | retried; `datalogger/alert/commit` set | none beyond the retry: if the database stays unwritable, the data are lost (accepted) |
| an `end_experiment` `stop` fails | the device gets `restart_reactor` and comes back `idle` | the end goes on |
| the datalogger is stopped | the last events and checkpoints, commit checkpoints included, written as they arrive, up to 30 s | — |
| the database is busy (manager write, `query`) | commits fail after 1 s; after a commit checkpoint the device's later items are held; `flush` `Unavailable`; the board grows within the byte bound | the committer retries (commit checkpoints each second, the rest at the next interval); the manager retries `flush` |
| a cq send finds a full buffer | request: `Unavailable`, not delivered; reply or live stream item: the connection is closed; a data-stream thread's live message: lost, its connection closed, its full state re-sent blocking by that thread when it next sends and reconnects; the start of a subscription: retried every 10 ms, closed after 5 s without progress | the client reconnects; a subscriber re-sends `listen` with its last `seq`s |
| a stale "on" arrives after a newer request | dropped if expired; refused by the per-lease number | — |
| a stale "off" arrives after a newer "on" | applied (the safe direction) | the reactor's next request |
| a script copy is missing or altered | the join is refused; the reactor stays `idle` with the error in its status | by hand; the manager doesn't retry the join |
| a deployment mismatch | the hello is refused and logged | redeploy |
| a message above `MAX_MESSAGE` (4 KiB) | can't happen by construction (4.2); if a bound is missed, `TooLarge`: a request is not sent, a reply becomes an error reply, a one-way message or stream item is dropped like an `EAGAIN` (the connection closed) | fix the bound; the size test (13) catches it before |

## 12. Costs and trade-offs

* **We own the protocol.** tarpc gives framing, request ids, deadlines,
  limits, cancellation and reconnects, tested by others. With our own,
  each corner needs our tests: replies after close, `EAGAIN` on each
  side, hello mismatches, reconnects, fairness, draining, fd lifetimes.
  `chibio-cq` is about 2500 lines plus about 300 for the macro, with
  tests of about the same size, against about 1800 lines of tarpc glue
  in `chibio-rpc`.
* **Two transports**, cq inside and tarpc outside, joined by one table
  per service. Each type is encoded in two formats; the round-trip tests
  cover both, including floats JSON can't carry.
* **`EAGAIN` closes connections.** A stalled server doesn't build up a
  queue that drains later: a slow client loses its connection when a
  reply finds the buffer full, a slow subscriber its subscription, a
  data-stream sender its connection. (The start of a subscription waits
  up to 5 s first, 5.2; a data stream's full state after a
  reconnect waits without limit, 5.1.) Call
  connections hold one call at a time, so they are hardly affected, but
  every closed connection makes the outcome of its pending calls unknown.
  The lock-up tests must show this causes no storms of reconnects or
  failed script actions.
* **One dispatcher per listener** is a single point of slowness: a
  blocking `Inline` handler stalls the listener. Hence the strict rules,
  the debug assertion and the supervisor's liveness polls.
* **Fewer ordering guarantees between callers:** each of a reactor's
  threads has its own connection, to the HAL and to the datalogger.
  The adapters are unaffected (`StepLock`); on the data stream the
  versions decide per key, and consistency across threads is per
  thread.
* **Lanes queue.** A method on the wrong lane is a new way for a stop to
  be delayed, so the classification is part of the contract.
* **More processes:** the datalogger and the manager, about 6 and 10 MB
  RSS on a 483 MB board, two more binaries (3.5 and 9.8 MB) in the small
  flash (about 500 MB free), two more crash scenarios. Measured in WP11b:

  | Binary | armv7 stripped | RSS device | RSS host |
  |---|---|---|---|
  | `chibio-supervisor` | 2.95 MB | 4.5 MB | 7.0 MB |
  | `chibio-hal` | 3.45 MB | 4.6 MB | 7.3 MB |
  | `chibio-datalogger` | 3.48 MB | about 6 MB | 6.1 MB |
  | `chibio-reactor` (each) | 6.33 MB | 8.7 MB (running) | 7.8–8.0 MB (idle) |
  | `chibio-manager` | 9.84 MB | 10.1 MB | 9.9 MB |
  | `chibio-web` | 4.32 MB | | 6.5 MB (no browser) |
  | `chibioctl` | 4.07 MB | | |
  | `chibio-hal-client` | 1.76 MB | | |
  | `chibio-hal-diag` | 1.55 MB | | |
  | **deployed, total** | **37.7 MB** | | |
  | `chibio-script-test` (not deployed) | 7.95 MB | | |

  Sizes: `deploy/build.sh` (release, `opt-level = "s"`, thin LTO, static
  musl; the linker leaves no symbol table). Device RSS: the hardware run
  with the real HAL. Host RSS: the release build for x86-64 (glibc) with
  `CHIBIO_RT=off`, `--backend sim` with 4 reactors and no experiment, 60 s
  after the start, `VmRSS`. With 4 reactors the stack takes about 60 MB
  on the device without the web (host: 62 MB, 68 MB with the web). `chibio-script-test` (`chibioctl script
  test`) is a development tool and stays off the device; `chibioctl
  script test` fails there.
* **An extra hop** for the web's commands (web → manager → reactor),
  estimated +0.5–1 ms on the device; invisible next to HTTP.
* **Messages above 4 KiB fail**, and a message can fail for lack of
  kernel memory (`ENOBUFS`). Large payloads go through the database or are
  sliced. Every message type needs a bound (4.2); a script hits some of
  them as load or script errors.
* **Captures are binary** (`chibioctl cq-decode`).
* **Thread-local connections** close with their thread; this affects only
  script and measure threads, which live for minutes or more.
* **A long transaction outside the datalogger** (manager writes, `query`,
  history reads) makes its commits fail busy or grows the WAL.
* Accepted: **a supervisor death is a power cycle** of all reactors (7).
* Accepted: **the manager is on the path to resuming experiments** (6.4).

What it gains: no tokio or JSON on the control path; at most one thread
hand-off per side (dispatcher to executor; three or four with tarpc, 2);
deadlines that can't become fresh; no in-flight limit inside the stack;
no polling of the reactors; no history load in the control processes;
outside load never in front of the stack's own requests; a small
supervisor; one job per process. Code is a little larger; runtime
behaviour is simpler (fewer threads, two entry points per process, no
hidden async, every method's class written down); the system as a whole
has more parts (two more processes, two transports, a subscription).

## 13. Implementation plan

**Branches.** `proposal-rpc-redesign` is the integration branch. Each
package runs on its own branch from it (`rpc-wp-<n>-<topic>`), in its
own worktree, done by a subagent; the coordinating session reviews and
merges it. Nothing goes into `master` without the user.

**Models.** Opus for every package with concurrency, safety or protocol
logic; Sonnet for `chibioctl`, docs, deploy and porting tests, with Opus
reviewing failures.

### Phase A (done)

Merged into `proposal-rpc-redesign`:
* WP0 contracts and method tables, with the lock audit (rpc-methods.md);
  the collector proposal copied in;
* WP1 `chibio-cq`: the transport, its tests over real sockets, the
  latency benchmark, the non-blocking `tracing` writer, `PidLock`;
* WP2 the `service!` macro, the method tables, typed clients and
  adapters;
* WP4 `chibio-datastore` (the datalogger's predecessor): board,
  committer, subscriptions, gaps in `seq`, crash test, on cq;
* WP5 the reactor sends its data to the datastore (reads gone from the
  reactor); the supervisor runs the datastore and the experiment
  lifecycle and publishes its system state; WP5b scripts by path in the
  experiment's copy, hashes and declarations in the database;
* WP8 the web and `chibioctl` on the datastore (no more polling);
* WP9a stack tests with the datastore; WP11a deploy knows the datastore.

In this state the HAL, reactors and supervisor still serve tarpc, the
supervisor runs the experiment lifecycle and links SQLite and Rhai,
reactors number their records, send samples and read script hashes and
their resume state from the database (`open`), messages may be up to
64 KiB, and the web and `chibioctl` read SQLite and subscribe
themselves. **WP0b**, the phase B method tables, is signed off.

### Phase B

**The web and `chibioctl` are broken from WP13a until WP13c.** WP13a
removes the supervisor's `health` and changes the processes they talk
to, WP13b1 the data stream they read in phase A, and WP13c moves them
onto the manager. Their tests don't block the "done" of WP13a to WP13b3;
each of those packages says which of them it leaves failing. WP7 runs
only the command part of `chibio-web/tests`.

**No interim resume code.** Between WP13b1 and WP13b3 the resume path
(phase A's `open` and checkpoint blob are gone, the manager's resume
isn't there yet) and the stack tests that depend on it may fail;
WP13b1, WP13b2 and WP13b3 each say which. Nothing is written to bridge
the gap.

**WP2b the wire types.** Opus. After WP0b, before every package that
uses them (WP13a, WP13b1 and later). In `chibio-api` and `chibio-cq`,
types and codecs only, beside phase A's, with round-trip tests. It
changes no method table and no caller: the datalogger keeps phase A's
methods until WP13b1 switches them. Old and new never coexist on the
wire, so WP13b1 may reuse ids.
* `Entry {key, value, version, meta}`, `Meta`, the key namespaces (5.1); `ValueBatch`, `EventBatch` and `EventRecord`
  without device, number or times; the arguments of `checkpoint(commit,
  sync)`;
* the datalogger's numbered and stamped items: the stored `Record` with
  `seq`, `t_wall`, `t_mono`, `boot_id`, `t_exp`, `t_tentative`,
  segment and slot; the stream items `Reset`, `Start`, `DeviceStart`,
  `Values`, `Events`, `Checkpoint`, `History`, `Committed`,
  `Connection`; `ListenRequest` without the `state` flag;
  `FlushReport`; `DataloggerLiveness`;
* the bounds and `MAX_MESSAGE` as constants (4.2).

**WP3 HAL on cq.** Opus.
* `HalCore`: the per-lease sequence number with the lease-holder check
  (4.8); the completion forms (4.6), re-routing from the job, the
  synchronous wrappers on the `Clock`; `wait_events` with `Responder`s in
  the `EventHub`, expiring on `hal-safety`; the explicit deadline,
  replacing the thread-local one; the join counter for `all_off`,
  `all_off_everywhere` and `release`.
* `chibio-hal`: `serve_hal` over cq with both listeners; start-up and
  shutdown order unchanged; `chibio-hal-client` over cq.
* Tests: the HAL stopped with an expired "on" and an "off" buffered on
  one connection: on resume the "on" is dropped and the "off" applied; a
  switch-off sent on a fresh connection to a stopped HAL is applied on
  resume; a switch-off (`set_outputs` all 0, `run_pump` duration 0,
  `stop_pumps`, `release`) is never refused as stale.
* The HAL's message bounds (4.2): `wait_events` answers at most 16
  completions; lease holder names at most 64 B (`acquire`); texts cut to
  `MAX_EVENT_TEXT` where made; at most 16 active faults; `devices` and
  `scan` as `DeviceSummary` per slot. WP3 owns the change of `health`
  (trimmed, paged by slot, the supervisor's only) and the new `hal_info`
  (static configuration), types and callers included: the reactor reads
  `started_at` and the `SafetyConfig` from `hal_info`. It adds every HAL
  message to the size test (4.2), asserting 4 KiB already while phase
  A's transport still allows 64 KiB.
* Done when: `chibio-hal` tests (`server_sim.rs`) and hal-core tests pass,
  the virtual-clock tests included; the lease-holder check is written
  down, the manager's forwarding included.

**WP13a the small supervisor.** Opus. After WP2b, before WP6.
* Phase A's adoption removed; `RuntimeDirectoryPreserve` goes.
* The pipe (7): `pipe2(O_CLOEXEC)`, fd 3, a watcher thread in each child
  independent of its dispatcher.
* The unit: `KillMode=mixed`; start order HAL, datalogger, reactors,
  manager, stop order the reverse (7); the web stays its own unit.
* The datastore renamed `chibio-datalogger`, with its stop sequence
  (5.3), still on phase A's methods; the reactor's final records and
  phase A's `commit` as its last messages.
* The supervisor keeps publishing its system state over phase A's
  `publish_system`; health as keyed state is WP13b1's. The supervisor's
  `health` and `list_reactors` go here (the web and `chibioctl` broken
  from here on, above).
* No experiment state in the supervisor's process management; a reactor
  process for every present device. Its phase A experiment code
  (lifecycle, SQLite, Rhai) stays only as the interim caller of the
  reactors until WP13b3 moves it to the manager and deletes it.
* The presence notices and `presence_ping` (7).
* Non-RT children judged by exit or the long timeout of their liveness
  call (the manager's `ping` from WP7 on).
* Tests: supervisor `SIGKILL`ed: every child exits through the pipe, the
  HAL switches off first, the stack comes back; notices against a fake
  manager listener: one per start, restart and end, in order; with the
  listener absent nothing blocks and the newest state per device arrives
  within about a second once it appears; a ping brings every reactor's
  presence; the datalogger stopped under load (8 simulated reactors
  sending): nothing that reached it before the end of its stream is
  lost, and it exits within the bound.
* Done when: these tests and the supervisor's and datalogger's existing
  tests pass on the host (not the web's and `chibioctl`'s).

**WP6 reactor and supervisor on cq.** Opus. After WP13a, alongside WP3,
against a fake HAL until WP3 lands.
* Reactor: `HalClient` over cq (no connection to the supervisor);
  `serve_reactor` over cq with its classes and lanes, replacing the
  `api-hal` threads and the `off_runtime` helper; signals without tokio.
* Supervisor: its server (lane `api`) and clients over cq.
* Done when: `chibio-control/tests/rpc.rs` and the supervisor unit tests
  pass.

**WP12 `chibio-script`.** Opus. Before WP7. The Rhai engine and the
loader of a script's top level move out of `chibio-control`; the
reactor's behaviour is unchanged (its script tests pass unchanged). The
manager's `scripts()`, `experiment_scripts()` and the experiment's
creation use it (the supervisor until WP13b3). Measure the manager's
binary size with Rhai.

**WP7 manager.** Opus. After WP3, WP6, WP12 and WP13a: it forwards
over cq to the HAL, the reactors and the supervisor, and is a
supervised child with `ping`.
* `chibio-manager` (`chibio-rpc` renamed): the generated tarpc servers
  over `CqMux` clients for the HAL, the reactors and the supervisor's
  remaining calls; `reactors.json.sock` with the device argument;
  `sysconfig` and `experiment_config`; the in-flight limits and the
  urgent lane; the absolute deadline from the tarpc request; started by
  the supervisor as a non-RT child; `manager.sock` with `ping`.
* The web and `chibioctl` point at the manager's sockets for commands;
  their routes are unchanged.
* Tests: the command part of `chibio-web/tests` against fakes served
  over cq through the manager (the rest waits for WP13c); the manager stopped (`SIGSTOP`) with a `manual_set` buffered:
  it expires; the manager killed while the web streams; the supervisor
  sees a hung manager by its `ping`.

**WP13b1 the data stream and the datalogger.** Opus. After WP2b and WP6.
* The datalogger's method table switched to phase B's: `event`,
  `value` and `checkpoint(commit, sync)` replace `append`, `publish`,
  `publish_system` and `commit`, together with all their senders (the
  reactor's and the supervisor's data-stream senders), so old and new
  never coexist. The datalogger's `health` becomes liveness only,
  `flush` comes with its capped `FlushReport`, the `Start` item is split
  into `DeviceStart` items.
* Health as keyed state (5.1): the supervisor publishes `hal/…` (from
  its liveness poll of the HAL's `health`: WP3's trimmed one, phase A's
  until WP3 lands) and `system/…` on its data stream as `value` and
  `event` without a device; the datalogger its `datalogger/…` keys into
  its own stream; counters at most every 10 s; texts cut to
  `MAX_EVENT_TEXT`. `SystemHealth` goes. These messages join the size
  test (4.2).
* The senders' data-stream connections, one per sending thread with
  the thread and the process's `instance_id` in the hello, and their
  handling of full buffers (5.1, "Full buffers": direct non-blocking
  live sends without a lock, each thread's blocking full state with its
  kept removals on its own connection, `EAGAIN` closes that
  connection, unsent events per thread, the coordinator's whole keyed
  view and its wake-up by `cq-dispatch` on `EPOLLRDHUP`); the store's
  write version in every entry; and the start of a subscription with
  its retries (5.2).
* The reactor's side of 5.1: its keyed view over its own structures,
  changed entries only, metadata in the first set and on change; the
  full state as slices on a new connection (also the supervisor's);
  each thread's checkpoints of its own connection, within
  `CHECKPOINT_DELAY` of its first change, also while idle; unsent events up to their byte
  cap, then `records_lost`. Until WP13b2 the reactor sets
  `run/experiment` and a random `run/generation` at phase A's join.
  Phase A's sample building, the reactor's `seq`, `run/next_seq`,
  `run/last_flushed_seq`, its separate checkpoint data, dirty flag and
  checkpoint timer go. The resume path may fail from here until WP13b3
  (above); this package lists the tests that do.
* WP2b's `run/pending/<id>` key and its helper `keys::run_pending` (with
  its test) are removed: pending items are memory only (8).
* The datalogger of 5.1–5.3: consistent state per device, pending
  updates per connection, newest version per key, removed keys' versions
  until every connection has checkpointed since; the end of a
  connection and commit checkpoints (the other connections read to
  their end, held items, `sync` with `synchronous=FULL`); a thread's
  new connection and a restarted reactor's (old connections read to
  their end first, a new `instance_id` starts the device's state over;
  nothing written before the coordinator's first checkpoint); the queue's
  byte bound, reading stopped while it is full; numbers and times
  (device from the hello, the counter continued from the database,
  stamps at reading, `seq` and run context when applied, tentative
  stamps and their correction); history
  rows from checkpoints with the index `(dev, var, seq)`, and filling
  forward in `chibio-store-read`'s history and the CSV export; the
  `state` and `state_commits` tables, replacing phase A's checkpoint
  blob; `Reset` and the full state on every stream, items filled afresh;
  `flush` as a barrier; the WAL checkpoints; the clean-stop mark and
  `records_lost` after an unclean stop; no reopening of an experiment
  with an end. Phase A's gap and duplicate checks go.
* Tests:
  - a commit checkpoint followed at once by more updates and events:
    the committed state is exactly the checkpoint's; the later items are
    applied and relayed after the commit, in order;
  - with `sync` the transaction runs with `synchronous=FULL`;
  - the database locked until the queue is full: the datalogger keeps
    reading (as built), drops and counts new events and history rows,
    the stack keeps running; once the database is free, the next commit
    carries the state and `records_lost` events with the counts;
  - a commit checkpoint whose state names no open experiment completes
    at once and holds nothing;
  - a restarted reactor connects while its old connections still have
    unread messages: each old one is read to its end and committed
    first, then the device's state starts over; a thread that
    reconnects while its old connection has unread messages: the same,
    without the start-over;
  - a full state larger than the socket buffer is delivered (blocking:
    the send waits, it doesn't give up), and so is a subscription's
    snapshot larger than its buffer;
  - a live send that hits `EAGAIN` closes that thread's connection, and
    its next send reconnects with its full state, its kept removals and
    its queued events; the other threads' sends go on meanwhile;
  - values of one key from two connections: the higher version wins
    regardless of arrival order, also a removal against an older value
    that arrives after it;
  - a device's consistent state combines its connections' last
    checkpoints; a commit checkpoint on one connection commits it with
    what the other connections sent before it (the script threads' last
    values at `stop`), and items read after it on any connection are
    held until the commit is done;
  - `flush` with a device holding behind a commit checkpoint answers
    only after the items read before it are applied and committed;
  - the events after a reactor's last checkpoint are committed at the
    end of its connection;
  - with the datalogger absent the supervisor's threads never block, and the full
    system state arrives once it appears; a fault published with no
    experiment open is relayed and not stored, with one open it is
    committed;
  - a commit checkpoint during the datalogger's drain (5.3) is written
    by the shutdown writer;
  - a reactor killed between a checkpoint and later updates: its last
    consistent state is committed at the end of its connection and not
    discarded when it reconnects;
  - a key removed in a later join is gone from `state` after the first
    commit with the new `run/generation`;
  - a timer's key is removed when it fires, in the datalogger and, after
    the next commit, in `state`;
  - a checkpoint follows a change within `CHECKPOINT_DELAY`, also while
    idle; an idle reactor's state is relayed and never written; its
    events are relayed and not held;
  - a `record` variable with a non-scalar value: the error logged, the
    other variables' rows stored; a `record` variable that didn't change
    gets no new row and is filled forward; a removed one gets a null
    row; the first checkpoint after the device's state starts over, and
    the first of a segment, write every `record` variable; a variable without `record`
    gets no history row; a checkpoint that changed no `record` variable
    gets no row and uses no number;
  - events dropped by the reactor (its cap) are reported by a
    `records_lost` event with their count on the next connection;
  - rows numbered by the datalogger continue after its restart, above
    every stored `seq`; a `records_lost` event marks each device's lost
    interval after a kill, none after a clean stop;
  - every stream starts with `Reset` and holds the full state, also a
    re-subscription within one incarnation;
  - events and history rows are written in the order the reactor sent
    them, with the datalogger's times; an item's experiment time follows
    `run/time_base`; an event after a `run/segment` or `run/experiment`
    change carries the new value; wall times are tentative while the
    clock isn't trusted and before the first system state, and are
    corrected once it is trusted (same boot);
  - `flush` answers after everything sent before it is committed, also
    with a sender that keeps sending;
  - the datalogger killed and restarted while the reactors are idle:
    every reactor's coordinator is woken by `EPOLLRDHUP` and re-sends
    the whole keyed view and a checkpoint once the datalogger accepts,
    with no polling while it is up; idle threads stay unconnected; the
    next commit writes a consistent state; restarted in the
    middle of a reactor's full set: the partial set is never stored;
    restarted after an experiment's end was written: it doesn't reopen
    it;
  - a `value` whose send is lost (`EAGAIN`): the connection
    is closed and the stored state never holds an incomplete set;
  - the relayed items' sizes, built from maximal incoming messages.
* Done when: these tests and the datalogger's, reactor's and
  supervisor's tests pass on the host (not the web's and `chibioctl`'s,
  nor the resume-dependent tests it lists).

**WP13b2 the reactor's lifecycle.** Opus. After WP13b1.
* The state machine of 8: `join`, `resume`, `run`, `stop`,
  `lifecycle_state`, the generation check, the commit checkpoints, the
  first start's `run/config/<script>` keys, the restore from one keyed
  map. The supervisor's interim experiment code calls these messages
  instead of phase A's, until WP13b3.
* Pending one-shots and queued events in memory only, lost at a
  restart (8); the timers' keys keep their schedule.
* The bounds of 4.2 where they are checked: `MAX_VALUE_BYTES`,
  `MAX_KEY_BYTES`, `MAX_META_TEXT`, `MAX_KEYS_PER_SCRIPT`,
  `MAX_PENDING_PER_SCRIPT`; `MAX_EVENT_TEXT` cut where a text is made.
* `set_value` on any key but the actuator variables and keys with
  nothing behind them (5.1).
* Script time (controlscripts.md 5.1, 8 here): the runtime gives scripts
  `now()` only, experiment time on `CLOCK_MONOTONIC` from
  `run/time_base`. Phase A's `wall_now()`, `clock_confirmed()` and
  `info.dt_reliable` go, and with them the reactor's wall clock, its
  clock trust (its `time_status` polling), its segment decision by clock
  and its clock correction (`run/elapsed_s`, `run/last_commit_wall`,
  `run/segment_tentative`, `run/unresolved/…`). A resume in the same
  boot keeps the base; after a reboot a new segment from
  `run/continue_exp`. `info.dt`, `missed` and `first` stay.
* Phase A's script call `record(map)` goes: history comes only from
  variables declared with `record: true`, written at checkpoints.
  controlscripts.md loses the call; the standard scripts change:
  `od.rhai` exports the raw reading, the calibration's zero and true OD
  as recorded variables; `legacy_control.rhai` drops `record_cycle()` and
  marks the variables of its cycle row `record: true`. The legacy CSV's
  row layout isn't kept: the rewrite replicates legacy's control, not
  its output files.
* Tests, driving the reactor's messages directly:
  - a resume larger than 4 KiB arrives in chunks and is restored
    exactly, script fields with arrays and maps, timers and last runs
    included; a missing or repeated chunk makes `run` refused;
  - a delayed message with an old generation is refused;
  - `stop` sends its last values and events and a commit checkpoint
    with `sync` before the `run/` keys go; the final state is the one
    committed;
  - after a reactor restart a pending one-shot and a queued event are
    gone and the `every` timers keep their schedule; one more than `MAX_PENDING_PER_SCRIPT` is a script error at the
    emit; one more key than `MAX_KEYS_PER_SCRIPT` is a script error;
  - a value of 2 KiB plus one byte, a key of 129 B (declared, and a
    dynamic timer id) and metadata texts over 512 B are refused;
  - a deactivation sends the reset `state` fields and `persist: false`
    outputs; a resume restores no `status/` key;
  - `set_value` sets a script field and a `run/` key, refuses an
    actuator variable (`InvalidArgument`, use `manual_set`) and a
    `status/` key (`NotFound`);
  - a reactor killed and resumed within one boot: `now()` continues
    exactly (no gap, no new segment); a resume with another boot ID
    starts a new segment at `run/continue_exp`.
* Done when: these tests and the reactor's and script tests pass on the
  host (not the resume-dependent stack tests it lists; the reactor's own
  resume tests above drive its messages directly and pass).

**WP13b3 the experiment lifecycle in the manager.** Opus. After WP13b2
and WP7.
* Create, add, end, notes, names, delete, export, lists,
  `experiment_state` in the manager (6.2); the pointer; `members` and the
  ending mark; `add_device` refused for a member; end with
  `restart_reactor` for a failing `stop`, its `flush` retried while
  `Unavailable`, and the end written before `close_experiment`.
* The presence listener, the start ping, the state query and what
  follows (6.4); `flush`, the device's `state` rows, sent as chunks of
  entries below `MAX_MESSAGE`; `run/continue_exp` from `time_status`;
  one sequence per device, retried with the back-off (1 s to 60 s),
  shown in the device's join status.
* `MAX_MESSAGE` becomes 4 KiB in `chibio-cq` here, once everything
  fits: phase A's full variable snapshot and `StatePublish` would not,
  so the constant can't change earlier. `MAX_SCRIPTS_PER_REACTOR` and
  the encoded size of a script set checked by the manager
  (`validate_config`, create, `add_device`).
* **Message sizes** (with WP3 and WP13b1 for their parts): one
  test in `chibio-cq` per message type that travels on the queue
  (requests, replies, one-way messages, stream items), building the
  largest value the bounds allow and asserting that its encoded size
  with the header is at most `MAX_MESSAGE`; slices and chunks with the
  largest entry; relayed items from the largest incoming messages; the
  table in 4.2 is updated with the measured sizes.
* Half-created and half-ended detection (deleted, or ended again, by the user).
* The supervisor loses SQLite, Rhai and its lifecycle code; measure its
  binary size and RSS before and after.
* Tests:
  - a reactor killed while `running`, while `loaded` and mid-resume: it
    comes back `running` from its stored state, its records numbered on
    by the datalogger;
  - a reactor killed between an update and its checkpoint resumes from
    that previous checkpoint's state;
  - the manager killed mid-resume: at its restart the reactor left
    `loaded` gets `stop` and a fresh join; running reactors are left
    alone;
  - the manager killed after each step of create and of end: the next
    start finds and marks the experiment, joins nothing for a half-ended
    one; a half-created one can be deleted, a half-ended one ended again;
  - an end whose `stop` fails for one device: `restart_reactor`, the
    device comes back `idle`, the end completes;
  - `add_device` of a device that is already a member is refused;
  - the datalogger busy at an end's `flush`: retried each second, the
    end completes once it answers; still failing at the deadline: the
    experiment is half-ended and `end_experiment` again completes it;
  - presence lost while the manager is down: a reactor restarted
    meanwhile is joined after the manager's start ping;
  - a late device: joined as a first start when its reactor appears;
  - the supervisor killed during an experiment: after the restart every
    reactor resumes from its stored state;
  - a resume with another boot ID gets `run/continue_exp` from
    `time_status`: the last committed checkpoint's experiment time plus
    the wall-clock downtime with a trusted clock, plus 0 without;
  - a script set over 16 scripts, or too large to encode, is refused by
    `validate_config`;
  - the message size test above passes at 4 KiB;
  - `flush` before a device's first checkpoint after a datalogger
    restart reports no consistent state for it, and the manager resumes
    the device from its stored state;
  - the datalogger down at a resume: the manager retries `flush` with
    its back-off, shown in the join status; the reactor stays `idle`
    until it works;
  - a commit checkpoint is committed at once, without waiting for the
    interval; `run` and `stop` succeed with the datalogger down; a
    `flush` after `stop` has the final state committed.
* Done when: these tests and the full-stack tests (`full_stack.rs`, with
  the experiment calls on the manager) pass on the host (not the web's
  and `chibioctl`'s).

**WP13c live data, reads and the clients.** Opus for the manager, Sonnet
for `chibioctl`. After WP13b3.
* The manager as the datalogger's one subscriber; `watch_next` with its
  window and cursor; `Reset` handled by dropping the uncommitted window
  and a new epoch (`Reload` with the committed `seq`s); `System` items
  from the datalogger's device-less `values` and `events` items,
  `Datalogger {up}` when the subscription breaks or comes back; phase
  A's `open` and `Gone` item removed from the datalogger; a gone
  device's live state dropped at its `gone` notice.
* The live state in the manager (6.6): consistent state and pending
  updates per device, from the subscription alone; `state(device,
  prefix)`; `watch_next` with its (device, prefix) filter, one `state`
  item per checkpoint, a fresh cursor starting with the filtered state.
  Phase A's `variables` and `script_state` go; the web and `chibioctl`
  use `state`.
* `history` (paged), `records`, `query`.
* The web on the manager only (9.1): no SQLite, no cq client; plots skip
  (and log) non-scalar values, as does the CSV export, and fill forward
  (history rows only where a value changed, 5.1); `history` items in
  `watch_next`.
* `chibioctl` on the manager only, and the offline mode (9.2).
* Tests: `watch_next` across a datalogger restart (`Reset`, reload), a
  manager restart (reload), a cursor older than the window (reload), an
  empty poll (answer before the deadline); system state as `System`
  items and the datalogger down as `Datalogger {up: false}`; many web
  clients' long polls against the in-flight limit; offline mode refused
  while the stack runs; the manager never exposes a state between an
  update and its checkpoint (`state` and `watch_next`); a live change
  appears within `CHECKPOINT_DELAY`; a filter by prefix passes only its
  keys; a datalogger restart replaces the device's state at its first
  checkpoint, removed keys reported; an idle reactor's state is visible.
* Done when: these tests, `chibio-web/tests` and the browser app pass;
  the browser app is checked by hand in the preview with the simulator
  stack.

**WP14 real-time priorities.** Opus. After WP3, WP6 and WP13c. The rules
of section 10.
* Tests: a script stuck in a loop is paused at its soft limit, at its
  next Rhai operation, and counts it in its status (host: `SIGXCPU` sent
  by the test; device: by the kernel, about 5 % of the CPU); a spinning
  non-script RT thread kills its process at about 1 s, under the
  reactor's and under the HAL's setting; a join of the largest library
  script runs in the `lifecycle` lane at normal priority.

**WP9b stack tests.** All T2 suites again. New lock-up cases: `SIGSTOP`
of the HAL with full buffers; `SIGSTOP` of a reactor while the HAL
replies to it (`EAGAIN`, closed connection, reconnect without a storm); a
reactor with a long `manual_measure` while a stop arrives; `SIGSTOP` of
the manager and of the datalogger under RT load: not killed in a loop.

**WP11b deploy.** The manager and the datalogger in the deploy and
campaign scripts; the new unit file. Measure stripped sizes and RSS.

**WP10 docs.** Sonnet, checked by the coordinating session, through both
phases: design.md, hal.md; DEVELOPMENT.md (new processes, `cq-decode`,
`watch_next`, offline mode); usermanual.md (the commit interval,
half-created and half-ended experiments, `chibioctl db query`);
FAULT-TEST-PLAN.md (new failure cases); openissues.md (the stale-on
entry narrowed, the new entries from section 12).

### Validation

Device steps only with the user's OK for each, following the
`deploy-and-run-on-device` skill.

* **V0 device spike** (phase A; in `/root/chibio/dev/proposal-rpc-redesign/`,
  no actuators, no hardware lock): the round trip and CPU per call of
  `SOCK_SEQPACKET` against tarpc; the default send buffer and the limit
  of `SO_SNDBUFFORCE`; a 64 KiB message under memory pressure; MessagePack
  against JSON CPU for a variable snapshot and records. Its numbers
  replace the host estimates.
* **V1 host** (phase A): the whole host suite including the `--ignored`
  T2 suites; CPU of the stack with 4 simulated reactors and one browser
  against `master`.
* **V2 on-device simulator** (phase A; hardware lock, own directory, no
  actuators): `fault-campaign.sh --set device-sim`; CPU at idle with 4
  simulated reactors and one browser against the priorities report §3.2;
  flash write volume at a 60 s commit interval. Done when the campaign
  passes as on `master`, idle CPU is lower and flash writes are not
  higher.
* **V3** (phase B) the simulator stack on the device: the device-sim set,
  CPU and latency against phase A, the time and CPU of a `history` page
  and of `watch_next` with one browser.
* **V4** real hardware: the device-h0, h2 and h1 sets of the fault
  campaign; then a supervised run with the standard scripts on all
  connected reactors (stirring 0.5 with the legacy spin-up, heater within
  the skill's rules), comparing control output with today's build. Done
  when the campaign sets pass as on `master`, a HAL call's latency is
  lower than today's, and there are no new open issues of severity
  "data" or "safety".

### Order

```
phase A (done): V0 ─► WP0 ─► WP1 ─► WP2, WP4 ─► WP5 ─► WP8 ─► WP9a, WP11a ─► V1 ─► V2

phase B:
WP0b ─► WP2b ─┬─► WP3 ─────────────────────────┐
              ├─► WP12 ────────────────────────┤
              └─► WP13a ─► WP6 ─┬──────────────┴─► WP7 ──┐
                                └─► WP13b1 ─► WP13b2 ────┴─► WP13b3 ─► WP13c ─► WP14 ─► WP9b, WP11b ─► V3 ─► V4

WP7 after WP3, WP6, WP12 and WP13a; WP13b1 after WP6; WP13b3 after WP7 and WP13b2
the web and chibioctl broken from WP13a until WP13c; the resume path from WP13b1 until WP13b3

WP10 alongside both phases
```

## 14. Open

* The `dev` value of the device-less `system` records (source `system`, no
  reactor) in the database; the datalogger numbers them with a counter
  of their own, like a device's.
* The exact `MAX_VALUE_BYTES` (2 KiB proposed), `MAX_KEY_BYTES`
  (128 B), `MAX_META_TEXT` (512 B), `MAX_EVENT_TEXT` (1 KiB),
  `MAX_KEYS_PER_SCRIPT` (256), `MAX_PENDING_PER_SCRIPT` (100) and
  `CHECKPOINT_DELAY` (about 1 s): defined by WP2b (4.2), settled once
  the size test (WP13b3) has measured the encodings; the byte bounds
  `MAX_UNSENT_EVENT_BYTES` (64 KiB, per sending thread) and `MAX_HELD_BYTES`
  (4 MiB, the datalogger's queue), WP13b1.
* The exact keys of the system state (`hal/…`, `system/…`,
  `datalogger/…`); WP13a.
* A reactor's readable name (`set_name`) is the manager's, per
  experiment; the supervisor knows no experiment, so `system/reactor/…`
  holds no name. Suggestion: the manager exports the names as keys of
  its own (e.g. `manager/name/<device>`) in its live state. The same
  for a device's join status (back-off, last failure; 6.4), e.g.
  `manager/join/<device>`. WP13b3, WP13c.
* The exact keys of `run/…` and `status/…` (how the status splits into
  parts, timer ids); WP13b2.
* The `RLIMIT_RTTIME` limits (script throttle 50 ms, pause 1 s, kill
  1 s; to be measured on the device), and the non-RT children's liveness
  timeout (60 s, unchanged by WP14; to be checked under RT load, WP9b).
* The `history` page size (5000 points until V3 measures it).
* One multi-call binary for the stack, if flash or RSS is tight (WP11b
  measured, section 12: 37.7 MB of binaries, about 60 MB RSS with 4
  reactors; the user decides).

## 15. Decisions

Decided by the user, December 2026.

**Processes**
* One job per process: the HAL the hardware; a reactor one reactor's scripts, without SQLite; the datalogger only the data stream; the manager the experiment lifecycle, all other database work and the outside clients; the supervisor only processes, presence notices, the system state and the clock trust.
* The manager is its own process, `chibio-manager`; the web and `chibioctl` reach the stack only through it; no `chibioctl --direct`; offline mode through `chibio-manager --offline`.
* The web stays its own systemd unit.
* The watchdog stays in the HAL with its gate unchanged; no separate watchdog process.
* Accepted: a supervisor death power-cycles the reactors; children die with the supervisor through a pipe, and the new supervisor starts everything afresh.
* Script threads run RT under `RLIMIT_RTTIME`, paused for 1 s at a 50 ms soft limit, outside locks; user code outside script threads runs in a reactor's `lifecycle` lane at normal priority.
* Every RT process (HAL, supervisor, reactors) is killed when one of its other RT threads runs 1 s without blocking: a spin in our code is a bug, a crash the tested recovery; no demotion.
* One RT priority per process (HAL above supervisor above reactors), not per thread, unless a concrete failure argues for a split (WP14b).
* mimalloc is the global allocator of every binary; the Zig libc's spinning allocator livelocked the device; a priority-inheriting lock around it was rejected; bounded allocation time is not needed (WP14b).
* No allocation in the steady state of the HAL's and the supervisor's loops where reasonably straightforward; not required in the reactors (WP14b).
* Crashes are handled, not optimised: some loss after a crash is accepted where avoiding it costs complexity.

**Transport**
* Phase A (transport, datastore, subscription) first, measured with a one-day device benchmark (V0), then phase B.
* The command queue: `SOCK_SEQPACKET`, MessagePack with named fields, the absolute request deadline.
* No thread is created to answer a command; sends never block.
* Messages are capped at 4 KiB (`MAX_MESSAGE`), header included, without fragments; every message type is below it by construction, its bounds checked where data enter (4.2).
* The per-lease sequence number in the HAL; switch-offs and `seq` 0 are never refused as stale; the manager forwards with `seq` 0.
* The phase B method tables in rpc-methods.md are the contract.

**Data stream and datalogger**
* The collector proposal is the datalogger's specification; this document wins where they differ.
* Three one-way methods to the datalogger: `event`, `value` and `checkpoint(commit, sync)`; the reactor never waits for the datalogger.
* All reactor state is keyed (`var/`, `script/`, `run/`, `status/`), sent as changed entries, a full state as slices; values are any plain data up to `MAX_VALUE_BYTES`, none a growing list.
* The run context (experiment, generation, segment, slot, time base), the run configuration, the timers and last runs are `run/` keys; pending one-shots and queued events are memory only, lost at a restart of the reactor process.
* Checkpoints mark consistent states, at the latest `CHECKPOINT_DELAY` after a change, also while idle; a commit checkpoint commits exactly its version, with `sync` also to flash; the end of a connection is a commit checkpoint.
* The senders number and stamp nothing; the datalogger numbers events and history rows per device and stamps times on reading; no duplicate or gap detection; the reactor reports dropped events with `records_lost`. Accepted: timestamps late by the socket wait.
* No sample records and no script `record(map)`: history rows are derived at checkpoints for changed `record: true` variables and filled forward by readers. Accepted: one value per variable and checkpoint.
* Legacy's control is replicated, not its CSV layout.
* The `state` table holds the stored state, written at each commit only for the open experiment that `run/experiment` names; a device's rows are replaced when `run/generation` changes.
* The datalogger corrects tentative wall times of the current boot once the clock is trusted; experiment time is never corrected.
* Health is keyed state in the stream (`hal/…`, `system/…`, `datalogger/…`); liveness calls are separate; static HAL configuration comes from `hal_info`.
* The system state goes through the datalogger, in memory only; nobody polls the supervisor.
* A subscription is one `listen`, then a one-way stream; a slow subscriber is cut off and may show stale data; every stream starts with `Reset`, the only handling of reused numbers.
* `flush` is a barrier and the only way to know a state is committed.
* The datalogger commits as much as it can on stop and runs the WAL checkpoints.
* The datalogger offers no queries to others; `query` is an expert interface without safeguards.
* Memory is bounded by the per-script key and pending limits, the senders' unsent-event caps with `records_lost`, and one byte bound on the datalogger's queue: when it is full the datalogger (as built) keeps reading, drops and counts new events and history rows, and the stack keeps running. A failed commit is not tried again; its records are lost and marked. A database that can't be written loses data (accepted).
* The data stream goes over one connection per sending thread, named `reactor-<device>/<thread>` in the hello, with no lock and no sender or connect thread; every entry carries the store's write version and the newest version per key wins; checkpoints are per connection and a device's consistent state combines its connections' last checkpoints; only a thread's own full state after its (re)connect is sent blocking, on its own connection, the coordinator's being the whole keyed view, woken by `cq-dispatch` on `EPOLLRDHUP`; a live send's `EAGAIN` closes that connection; at the cq level `EAGAIN` stays an error.

**Reactors and the manager**
* The reactor states `idle`, `loaded`, `running`, with `join`, chunked `resume`, `run` and `stop`, each with experiment and generation; `lifecycle_state` is a direct call.
* The manager joins and resumes the reactors on one-way presence notices from the supervisor, retried and coalesced; it pings the supervisor at its start and retries with a back-off of 1 s to 60 s, without a cap.
* The resume state is the device's rows of the `state` table, read after a `flush`; after a reboot the manager gives the experiment time to continue from (downtime 0 with an untrusted clock).
* Scripts get `now()` only, experiment time on the monotonic clock; the reactor has no wall clock and no clock trust.
* The reactor has no `status`, `variables`, `script_state` or `validate_config` call; the manager answers `state(device, prefix)` and `watch_next` from the stream and checks script sets with `chibio-script`.
* Clients see only consistent states.
* `set_value` sets any key except actuator variables (`InvalidArgument`) and keys without a writer (`NotFound`).
* The reactor's on-demand measurement is `manual_measure`, grouped with the manual calls.
* An experiment end goes on past a failing `stop` with `restart_reactor`.
* Accepted: a crashed reactor stays `idle` until the manager rejoins it; a badly broken manager resumes nothing.
* Half-created and half-ended experiments are shown with a clean-up action, never repaired automatically.
* Scripts never travel over the command queue nor go into the database: they are copied into the experiment folder and named by path and hash.
* A hash mismatch fails a join hard; documentation and the export never fail; the export carries the `scripts/` folder.
* `sysconfig` is system-wide only, `experiment_config` per experiment; script parsing is in `chibio-script`; `scripts()` parses on every call, without a persistent cache.
* HAL `devices()` and `scan()` return a `DeviceSummary` per slot; the detail is only in `info(device)`.

**Plan**
* The wire types first (WP2b); WP13b split into WP13b1 (wire and datalogger), WP13b2 (reactor lifecycle) and WP13b3 (manager lifecycle); the web and `chibioctl` broken from WP13a until WP13c, the resume path from WP13b1 until WP13b3, without interim code; WP2b adds types only, WP13b1 switches the datalogger's methods and all senders at once; WP7 after WP3, WP6, WP12 and WP13a; WP3 owns `health` and `hal_info`; the `RLIMIT_RTTIME` hard-limit test is WP14's.
