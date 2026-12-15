# A command queue between the stack's processes

Status: **signed off by the user** (decisions in section 15). This
document describes the stack as it will be after phase B. Phase A is
merged; phase B follows section 13. It works out the user's draft
(`docs/rpc-redesign.txt`). It changes shared contracts (`chibio-api`,
`chibio-rpc`, which becomes `chibio-manager`, design.md §2, §3, §5, §7, §9,
hal.md); WP10 carries it into those documents.

The method tables (ids, classes, kinds, deadlines, callers, types) are
in [rpc-methods.md](rpc-methods.md). Its "Phase B tables" are the
contract; this document only names methods where the design needs them.

Related:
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
* **Sends never block.** A full socket buffer (`EAGAIN`) is an error: on
  a request the caller gets `Unavailable`; on a reply or a stream item the
  server closes the connection. The buffers are sized so that this
  doesn't happen in normal operation.
* **One connection per calling thread**, made lazily and local to the
  thread: no lock and no receiver thread.
* **One job per process:**
  - the **HAL** drives the hardware, as today;
  - each **reactor** runs one reactor's scripts, as today, but links no
    SQLite: it gets everything it needs from the manager;
  - the **datalogger** (`chibio-datalogger`) takes the data stream (the
    reactors' state, checkpoints and events, the supervisor's system state),
    numbers and timestamps what it receives (the senders number and
    stamp nothing), commits it to SQLite, history included, and serves
    one live subscription. It runs no queries;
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
* **One declaration per service.** The `chibio-api` traits stay the
  interface. The `service!` macro in `chibio-cq` generates the wire layer
  from one method list; thin hand-written adapters implement the traits
  on top.

## 2. Background and measurements

**What this replaces.** Before this work every link was tarpc 0.38 with
a JSON codec over Unix sockets (design.md §3). Each process had a
2-worker tokio runtime and ran every handler on tokio's blocking pool. A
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
over to codec CPU or to a socket round trip; V0 measures the device.

* **Transport.** A blocking round trip of a 64-byte request and a 32-byte
  reply over a connected `SOCK_SEQPACKET` pair: **9.4 µs median, 11.3 µs
  p99**. The socket round trip itself costs two context switches; the
  rest of tarpc's 43 µs is hand-offs.
* **Codecs** on real `chibio-api` types:

  | Message | JSON | MessagePack (named fields) | CBOR | postcard / bitcode / MessagePack as arrays |
  |---|---|---|---|---|
  | `set_outputs` args (3 levels) | 145 B, enc 0.40 µs, dec 0.62 µs | 129 B, 0.46 / 0.40 µs | 112 B, 0.45 / 0.99 µs | postcard 59 B, 0.29 / 0.20 µs |
  | `VarSnapshot`, 60 variables | 17.4 KB, 26 / 150 µs | 14.0 KB, 22 / 124 µs | 13.0 KB, 21 / 165 µs | **fail** |
  | 23 sample records × 9 values | 9.9 KB, 15 / 188 µs | 7.7 KB, 12 / 168 µs | 7.7 KB, 10 / 200 µs | **fail** |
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
* **Socket limits** (default send buffer 212 992 B on the host; probably
  163 840 B on the device, V0 checks):
  - 26 messages of 4 KiB queued before `EAGAIN`; a send never wrote part
    of a message;
  - a 300 KB message failed at once with `EMSGSIZE`;
  - `net.unix.max_dgram_qlen` (10) doesn't apply to a connected pair;
  - the kernel puts at most about 64 KiB of a unix datagram into page
    fragments; the rest needs one contiguous allocation. The cap (4.2)
    is 4 KiB, one page: no message needs more, so no message needs a
    larger kernel allocation, and buffers are small and fixed.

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
                    ── ping, health (liveness) ──► reactors, HAL, datalogger
  chibio-reactor ── hardware ops ──► chibio-hal
                 ── values, events, checkpoints ──► chibio-datalogger ── history, events, state ──► experiment.sqlite
```

| Caller | Callee | Over | For |
|---|---|---|---|
| reactor | HAL | cq | the `Reactor` operations of its device; `hal_info`; `wait_events` |
| reactor | datalogger | cq | `event`, `value`, `checkpoint`, all one-way, on one connection |
| supervisor | HAL | cq | `health` (liveness and the `hal/…` keys), `scan`, `devices`, `force_release`, `reset_*` |
| supervisor | reactors | cq | `ping` |
| supervisor | datalogger | cq | `health` (liveness); `value`, `event` (one-way) |
| supervisor | manager | cq | presence notices (one-way) |
| manager | supervisor | cq | `presence_ping` (one-way); the outside clients' calls, forwarded on demand |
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

The watchdog stays the `hal-watchdog` thread inside the HAL, unchanged.
It toggles the pin only while its gate holds (no stuck executor, no bus
fault, no controlled power cycle; hal.md, "Watchdog"). The dispatcher is
not in the gate: that would be a new way to cut power to every reactor,
and isn't needed for safety. With a dead dispatcher the leases and TTLs
expire and `hal-safety` switches the outputs off. There is no separate
watchdog process.

### 3.4 Two listeners per serving process

* `<name>.sock` for the stack's own processes;
* `<name>.ext.sock` for the manager, served by a second dispatcher.

So the stack's dispatcher can run real time, and outside requests are
handled at normal priority, never in front of a reactor's.

### 3.5 Threads

| Process | Threads |
|---|---|
| HAL | `cq-dispatch`, `cq-dispatch-ext`, executors, `hal-safety`, `hal-maint`, `hal-watchdog`, pipe watcher |
| reactor | `cq-dispatch`, `cq-dispatch-ext`, lanes `api`, `lifecycle`, `measure`, coordinator, adapters, scripts, measure, script-completions, `ds-send` (state, checkpoints and events to the datalogger), shutdown, pipe watcher |
| supervisor | `cq-dispatch`, `cq-dispatch-ext`, lane `api`, `sup-presence` (presence notices), `sup-publish` (system state), `sup-*` monitoring |
| datalogger | `cq-dispatch`, `cq-dispatch-ext`, lane `store`, committer, shutdown writer, pipe watcher |
| manager | tokio (2 workers, blocking pool for SQLite and `query`), `cq-dispatch` (presence notices), pipe watcher |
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
  `EAGAIN`; it never writes part of one. That keeps "`EAGAIN` is an
  error" simple: a stream socket would be left mid-message.
* **Concurrent sends.** Several threads may send on one connection; each
  message arrives whole. Executors send replies directly.
* **Peer death** is seen at once (EOF, `POLLHUP`). `SO_PEERCRED` gives the
  peer's pid for logs.
* **Fits the existing code:** directory 0700, socket 0600, the same
  stale-socket handling, `epoll` and `poll` like any fd.

The header's length prefix is a check, not the framing: a message whose
prefix doesn't match the received length is a protocol error, and the
connection is closed.

**Not shared memory.** It would save two syscalls and a copy, a few µs,
next to a 0.5–1 ms I2C transfer. It would give up the process boundary
(a crashed or wedged peer holding a mailbox lock, garbage in the
mailbox), hide peer death, need its own life cycle and wake-ups without
`epoll`, and outsiders couldn't use it.

### 4.2 Messages and buffers

* **Size.** `MAX_MESSAGE` = 4 KiB, header included (32 B request
  header, 24 B reply header): one page, so the kernel never needs a
  larger contiguous allocation, and every buffer is small and fixed.
  There is no fragmentation. A larger message is refused with
  `TooLarge`: by the sender for a request, by the server (an error
  reply) for a reply. Nothing needs more: state travels as keyed
  entries, in slices; history is derived from checkpoints; resume state
  comes in chunks of entries.

  **The rule: every message type is below `MAX_MESSAGE` by
  construction.** Each message is either of fixed shape, or a list
  filled item by item up to the limit, where the largest item plus the
  envelope fits (so a slice always holds at least one item). Health is
  not a reply but keyed state in the stream (5.1), one small value per
  key. The bounds are checked, and texts cut, where data enters the
  stack, never by cutting a message:

  | Bound | Value | Checked |
  |---|---|---|
  | `MAX_VALUE_BYTES` | 2 KiB, one encoded value | where it is set: `set_value`, `manual_set` (`InvalidArgument`), a script's write (script error) |
  | `MAX_KEY_BYTES` | 128 B, one key | where it is declared: a script with a longer variable, field, timer or handler key fails to load |
  | `MAX_META_TEXT` | 512 B, a key's metadata free texts together (description, unit, label, group, …) | where declared: a script error at load |
  | `MAX_EVENT_TEXT` | 1 KiB | every free text, cut where it is made: event texts (`script_error`, `script_log`, …), error texts in replies, and the texts in health and info (`last_error`, `stopped_reason`, `last_exit`, a slot's or fault's `detail`, datalogger alerts). `current_op` is an operation's fixed name |
  | `MAX_SCRIPTS_PER_REACTOR` | 16 | by the manager (`validate_config`, create, `add_device`), together with a check that the encoded `join` and run configuration fit |
  | lease holder name | 64 B | `acquire` (`InvalidArgument`) |

  Device ids are at most 64 B, experiment folder names about 90 B
  (timestamp and a sanitised name of at most 64 characters).

  **Size per message** (MessagePack with named fields; "estimate"
  means computed from the types, not measured; WP13b's test measures
  them):

  | Message | Estimate | Bounded by |
  |---|---|---|
  | a control call or reply (`ping`/`PingInfo`, `lifecycle_state`, `run`, `stop`, `activate_script`, `release_manual`, `manual_keepalive`, `presence_ping`, a presence notice, `open_experiment`, `time_status`) | 50–300 B | fixed fields; ids and folder names as above; `manual_keepalive` at most 17 resources |
  | `set_value`, `manual_set` (request and reply) | at most about 2.3 KB | `MAX_KEY_BYTES` + `MAX_VALUE_BYTES` |
  | one state entry (key, value, metadata) | at most about 3.1 KB | `MAX_KEY_BYTES` + `MAX_VALUE_BYTES` + metadata (`MAX_META_TEXT` and fixed fields, about 0.9 KB); the metadata holds no value of its own |
  | a `value` message, a `resume` chunk, a `Values` stream item | below 4 KiB, at least one entry | filled entry by entry; the largest entry plus envelope (experiment, generation and index in a chunk, the device in a stream item) is about 3.3 KB |
  | a `checkpoint` (its `commit` flag only) | about 5 B | fixed |
  | a `Checkpoint` item | about 100 B | fixed fields: device, the datalogger's `seq`, wall and monotonic time, `commit` |
  | an `event` message, an `Events` item | below 4 KiB, at least one event | split between events; one event at most about 1.5 KB (small fixed fields, texts cut to `MAX_EVENT_TEXT`); on the wire from a sender without number, device or times, in an item with the datalogger's `seq` and times |
  | `join` | about 170 B per script (name, path, SHA-256 in hex, the name again in `activate`); 16 scripts about 2.8 KB, so a realistic set (15 or fewer) fits | `MAX_SCRIPTS_PER_REACTOR` and the manager's size check of the set |
  | `manual_measure` request and reply (`MeasureResult`) | at most about 600 B | at most 11 bands, 13 illumination outputs; a spectrum reading about 25 B |
  | HAL `measure_spectrum`, `read_temperatures`, `sim_snapshot` | 0.1–1.3 KB | fixed: 11 bands, 13 outputs, 4 pumps |
  | HAL `info` (`ReactorInfo`) | about 1 KB, at most about 3.6 KB | 13 outputs, 4 pumps; at most 17 leases (one resource each at least), holder names 64 B. A faulted device has no leases and no outputs, so its fault detail (`MAX_EVENT_TEXT`) never adds to them (at most about 1.5 KB) |
  | HAL `hal_info` (`HalInfo`: backend, version, `started_at`, `SafetyConfig`) | about 500 B | fixed fields; static, read once (no `uptime`: derived from `started_at`) |
  | HAL `health` (trimmed `HalHealth`, the supervisor's only) | about 0.6 KB (healthy 10 B, bus state 30 B, watchdog state 30 B, 8 slots about 50 B each); a page at most below 4 KiB | paged by slot: the first page holds the HAL-wide part (texts at most 2 × `MAX_EVENT_TEXT`), then slots until full (one slot at most about 1.2 KB); normally one page |
  | a health key in the stream (`hal/…`, `system/…`, `datalogger/…`) | 30–150 B, with a text at most about 1.2 KB | one small value per key (5.1), texts `MAX_EVENT_TEXT`; travels as an entry of the supervisor's `value` messages or a `Values` item |
  | HAL `wait_events` (`ActionEvents`) | at most about 2 KB | at most 16 completions per reply (about 120 B each); the rest come with the next call at once, as it continues after the last `seq` |
  | HAL `fault_list` | at most about 3.2 KB | at most 16 active faults (`fault_inject` refuses more; sim and tests only) |
  | HAL `devices`, `scan` (and the supervisor's `rescan`) | one `ReactorInfo` per known device: **unbounded** | **open** (14): proposed as pages |
  | datalogger `health` (liveness only: incarnation, healthy) | about 50 B | fixed fields; its health data are `datalogger/…` keys |
  | datalogger `flush` (`FlushReport`) | about 50 B per device | at most 32 devices listed, the rest counted |
  | `listen` request | about 80 B per device in `after` | the devices of one board; 32 fit |
  | the `Start` item | about 120 B per device | split: `Start {incarnation}`, then one `DeviceStart` item per device |
  | a `history` item | about 100 B, at most about 2.4 KB | one value (`MAX_VALUE_BYTES`) with its variable name (`MAX_KEY_BYTES`), the row's `seq` (the datalogger's), times, segment and slot |
  | `Committed`, `Connection` items | about 100 B | fixed fields |
  | an error reply | at most about 1.2 KB | one text, cut to `MAX_EVENT_TEXT` |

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
  | multiplexed connections, one-way streams to the datalogger, subscriptions | 1 MiB |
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
service name, the build version and the client's name
(`reactor-<id>/adapters`, …). The server answers with its build version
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
format that encodes every type unchanged; a standard format, so
`chibioctl cq-decode` turns a capture into JSON; exact for floats. Not
chosen: postcard or bitcode (a second set of wire types for a gain the
measurements don't justify; may be revisited per message if V0 shows the
codec matters), rkyv (own derives everywhere), CBOR (slower to decode),
JSON with `float_roundtrip` (the draft asks for a binary format).

### 4.4 Client side

**One connection per thread.** A `CqClient<S>` holds the socket path and
options, and keeps a connection per thread that uses it, made at that
thread's first call, in a `std::thread_local!` map keyed by the client's
id. The connection closes when its thread exits. (The `thread_local`
crate's `ThreadLocal` doesn't fit: it hands a dead thread's value, maybe
with an unread reply, to a later thread with the same id.)

A call: encode; `send(MSG_DONTWAIT)`; `poll` its own connection until the
deadline plus 250 ms grace; `recv`, discarding a reply with an older
request id (a late reply to a call that timed out); decode. No lock, no
receiver thread, no hand-off; a thread has at most one call outstanding.
`Arc<dyn Reactor>` stays shareable, so coordinator, adapters, scripts
and measure code don't change, and each script thread gets its own HAL
connection without noticing.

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
* **One-way senders** (`ds-send`, `sup-presence`, `sup-publish`) each use
  one thread and one connection, so their messages arrive in order, and
  never wait for the receiver.

**Connection counts.** Per reactor about 10 connections to the HAL
(adapters, coordinator, one per script, measure threads), one to the
supervisor, one to the datalogger: fewer than 100 for 8 reactors. Idle
connections cost almost nothing. A thread that calls once and ends would
reconnect each time (connect and hello, an estimated 0.2–0.5 ms on the
device); requests are therefore answered by long-lived threads.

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
  rpc-methods.md. The reactor answers no `status` call: its status is published as
  `status/…` keys and the manager answers it from the stream, like every
  other value. `lifecycle_state` stays a direct call: it is not a value
  but the reactor's phase, which the manager needs current for its join
  decisions, and it is not streamed.
* **Lanes are cut so that a stop never waits behind unrelated slow
  work.** In the reactor `manual_measure` (up to 60 s) has its own lane; the
  stops are on the `lifecycle` lane, where they wait for the lifecycle
  lock anyway.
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
  of the executor queue.

So a switch-on never runs after its deadline, and a switch-off is never
dropped (design.md §3.2).

**Closing never drops a request.** On EOF or `EPOLLHUP` the dispatcher
first reads and dispatches everything still queued on the connection,
then closes it. A client that timed out and left has still delivered its
switch-off (its reply is dropped).

**Order.** One connection's requests are handled in the order sent, and
`Deferred` jobs are queued in that order. With the absolute deadline this
removes stale "on" requests overtaking newer ones on one connection. The
adapters serialise their calls through the `StepLock`, each answered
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
both `Inline`) time out when a
dispatcher hangs, and the supervisor restarts the process. The non-RT
children (datalogger, manager) may be starved of CPU by the RT processes
for a while without being broken: the supervisor judges them by their
exit or by a much longer health timeout (60 s to start with; WP14 sets
it), so a starved child isn't killed in a loop.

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
  don't change.
* **`wait_events`** registers its `Responder` with the `EventHub`;
  `notify` answers every waiter whose `after_seq` is covered; expiry runs
  on `hal-safety`. One implementation for the in-process and the cq path,
  in virtual and real time.
* **The deadline** is an explicit argument, replacing the thread-local
  request deadline.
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

**The adapters stay hand-written** (short, rarely changed): the cq
clients implementing the `chibio-api` traits (`Controller`, `Reactor`
through `.device(id)`, `HalAdmin`, …); the `…ServerOps` implementations
mapping flat methods onto the traits and completion forms; the manager's
forwarding, one generic function per service. Generating the mapping onto
traits with `&str` and slice arguments would make the macro large for
little gain. So every component is still written against the
`chibio-api` traits, and the in-process core, the cq client, the tarpc
client and test fakes are interchangeable (design.md §2.2). A new method
goes into its table and its trait; the compiler points at each adapter.

| Crate | Content | Used by |
|---|---|---|
| `chibio-cq` | the transport, the macro, the service tables and wire types, the cq clients and servers; no tokio, no tarpc | every process |
| `chibio-manager` (today's `chibio-rpc`) | lib: the tarpc services and async clients, from the same tables; bin: the manager | web, `chibioctl`, manager |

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
  the in-process `HalCore` and its callers don't change.

**A switch-off is never refused as stale.** `set_outputs` with all levels
0, `run_pump` with duration 0, `stop_pumps` and `release` are applied
whatever their number; the highest number becomes the larger of the two,
so an older "on" arriving after them is still refused. A stale off after
a newer on still switches off, the safe direction; the output stays off
until the reactor's next request. Refusing an off is never worth the risk
that the number is wrong. `pulse` is a switch-on and is checked.

**Why it adds no new issue.**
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
urgent connections are not ordered against each other, so it forwards
outside clients' output requests with `seq` 0. WP3 checks every lease
holder against this rule and writes it down.

## 5. The datalogger

### 5.1 The data stream

`chibio-datalogger` is the collector of the collector proposal (its
§3.1–3.5) on the command queue. It takes the data stream and nothing
else:
* each reactor's **state**, as keyed entries (below), changed entries
  only, latest value wins: one continuous stream of key and value pairs;
* each reactor's **checkpoints**: everything sent before a checkpoint
  gives a consistent state. A checkpoint also takes the place of a sample:
  from it the datalogger derives the history (below). A checkpoint is an
  offer: "this is a consistent state; you may commit it". With `commit:
  true` it is a command: commit it now (below). It carries nothing else;
* each reactor's **event records**, sent without acknowledgement. They
  are the only records on the wire; there are no sample records. Each
  is made by the runtime with small fixed fields; its free texts (the
  message of `script_error`, of `script_log`, …) are cut to
  `MAX_EVENT_TEXT` (about 1 KiB) when it is made, so an event encodes to
  at most about 1.5 KB and a batch splits between any two events;
* the supervisor's system state, latest value wins, in memory only;
* one commit per `commit_interval` (60 s by default) for all devices,
  and one at each checkpoint with `commit: true`.

All of it arrives as three one-way methods: `value` (keyed entries),
`event` (event records) and `checkpoint(commit: bool)`. The supervisor
sends `value` and `event` only, without checkpoints.

**The senders number, stamp and name nothing in their messages.**
* **The device** comes from the connection: a reactor names itself once,
  in the hello (4.3, client name `reactor-<device>/ds-send`); `event`,
  `value` and `checkpoint` carry no device. The supervisor's connection
  (`supervisor/sup-publish`) is the system sender, without a device.
* **Order** comes from the connection: everything a sender sends travels
  in order over its one connection and is processed in order, so the
  datalogger knows which events and values precede which checkpoint.
* **No duplicates:** a send is either delivered or fails with `EAGAIN`
  and is retried or dropped; nothing is sent twice, and values are
  idempotent. There is no duplicate detection.
* **Gaps are reported by the reactor:** it knows when it drops events
  (it gave up on a send, see `event` below). It then closes the
  connection and, on the new one, sends a `records_lost` event with the
  count (and the time range, if known). There is no gap detection by
  numbers.
* **The datalogger numbers** what it receives, per device (the system
  sender counts as one): each event and each history row gets the next
  `seq` of the device's counter. At start the counter continues from the
  highest `seq` stored for the device in the open experiment (its one
  read of the database); within one incarnation it never goes back, also
  across experiments. The database key stays `(dev, seq)`, with the
  datalogger's `seq`. Uncommitted items in the stream (5.2) carry these
  numbers too, so `listen`'s `after`, `watch_next`'s cursor and
  `history`'s paging use them.
* **The datalogger stamps the times**: every event and every checkpoint gets
  the wall time and the monotonic time at which the datalogger reads it
  from the connection. The experiment time is computed from the
  monotonic time and the device's time base (below); the segment and
  the slot come from the device's state as it stands when the item is
  read (pending updates included); the wall time is tentative while the
  supervisor's `system/time` says the clock isn't trusted. Cost: a timestamp
  is late by the time the item waited in the socket buffer, normally
  milliseconds, at most the length of a datalogger stall (a slow SQLite
  commit, about 0.1–1 s). Accepted: the history's resolution is one
  checkpoint anyway, and control uses the reactor's own monotonic
  clock, not these times.

**A reactor's state is a set of keys**, each with one value. All of it
is keys, on the wire, in the datalogger, in the database and in the
manager:

| Key | What |
|---|---|
| `var/<name>` | a declared variable |
| `script/<script>/<field>` | one `persist` or `state` field of a script |
| `run/…` | the run part: `run/experiment`, `run/generation`, `run/slot`, `run/segment`, `run/time_base` (the experiment time at a monotonic instant, and the boot ID; 8), `run/active/<script>`, `run/timer/<script>/<id>`, `run/last_run/<script>/<handler>`, `run/config/<script>` (path and SHA-256, set at a first start; the run configuration); `run/continue_exp` only in resume chunks (6.4) |
| `status/…` | the reactor's status, one key per part; shown, never resumed |

* **An entry** is a key, a value or none, and optional metadata. An
  entry without a value removes the key (a timer that fired, a script
  that left).
* **Values are plain data:** a scalar, an array or a map. The encoding
  describes itself, so the wire, the datalogger, the `state` table and
  the manager pass any value through unchanged. Declared variables keep
  their declared-type check where they are set (the reactor), so in
  practice only script fields carry arrays and maps. Consumers that need
  scalars check: a `record` variable whose value isn't a scalar of the
  history's types is logged as an error and gets no history row (the
  other variables' rows are written); the CSV export and the web's plots
  skip and log such a value too.
* **No value is a growing list:** every timer, last run and active script
  is its own key. Each value encodes to at most
  `MAX_VALUE_BYTES` (8).
* **Metadata:** type, owner, role, direction, unit, description,
  `record`, and the kind (`input`, `output` with its `persist` flag,
  `persist`, `state`, `run`, `status`). It travels in the first set
  after a new connection and when it changes; other entries carry only
  the value. Its free texts together are at most `MAX_META_TEXT`; it
  holds no value of its own.
* **`record` concerns only the history.** Every key is streamed,
  checkpointed and shown live whatever its flag; `record: true` only
  tells the datalogger which `var/` keys get history rows at checkpoints.
  The datalogger knows the flag from the metadata, without asking.
* **The semantics stay per kind**, applied by the reactor: at a
  deactivation the reactor resets the script's `state` fields and its
  outputs with `persist: false` to their defaults and sends the changed
  keys; `persist` fields are kept. A resume restores only `var/`,
  `script/` and `run/` keys, never `status/`.
* **Who may write:** `set_value(key, value)` sets any key, ignoring
  direction and owner: inputs, script outputs, script fields, `run/…`.
  It is a debugging aid; nothing on the RPC side protects against
  malicious callers, and a script that owns the key overwrites it at its
  next write. Two exceptions: the actuator variables (kind `Raw` and
  `RawConfig`, `hw.*`) are set only through `manual_set`, with its
  session, dead-man switch and owner rules, and the heater is refused
  there as today. Ephemeral keys such as `status/…` need no rule: the
  manager forwards `set_value` to the device's reactor, whose keyed view
  maps `var/`, `script/` and `run/` onto its structures; a `status/` key
  has nothing behind it, so the write finds no target and is refused
  (`NotFound`). The same holds for the supervisor's system state, which
  has no writer at all. The web's HTTP API keeps its own, narrower
  rules.

**Full state as slices.** When a sender's connection is new (its start,
a datalogger restart, a connection closed after a failed send), the
datalogger drops whatever it still holds for that sender. The sender
then sends its whole state as several ordinary `value` messages, each a
slice below `MAX_MESSAGE` (4.2), split between any two entries, then a
checkpoint.
There is no `full` flag: nothing can go stale, since the state starts
empty on every new connection, and a lost send closes the connection,
so the next one starts with a full set again.

**Checkpoints are the reactor's job.** A reactor sends its
events, values and checkpoints from its `ds-send` thread over one
connection, so they arrive in order and are processed in order. It sends a checkpoint
whenever everything it sent before gives a consistent state:
after the updates that follow a handler run, an API write
(`set_value`, a manual change, an activation or deactivation) or its
start, and before any further update. It coalesces: it sends the
updates of one or more handler runs, followed by a checkpoint, at such a
boundary, at the latest `CHECKPOINT_DELAY` (about 1 s) after the first
change since the last checkpoint; it never sends part of one handler's
updates without the checkpoint before the next handler's. It sends checkpoints
also while idle (manual control). The checkpoint is only the `commit` flag,
normally `false`.

**What a record's header held is state.** The experiment, the join
generation, the segment, the slot and the time base are ordinary `run/`
keys (`run/experiment`, `run/generation`, `run/segment`, `run/slot`,
`run/time_base`),
sent when they change, checkpointed and resumed like any key; the
reactor sets `run/experiment` and `run/generation` at `run` and removes
them at `stop`. At a checkpoint the datalogger reads them from the
consistent state: it writes the state only into the open experiment
that `run/experiment` names (5.1, "At each commit"), and the history
rows take their segment and slot from there.

**The time base.** The reactor has no wall clock and no clock trust.
Its experiment time runs on `CLOCK_MONOTONIC`: `run/time_base` holds
the experiment time at one monotonic instant and the boot ID (8). The
monotonic clock is the same in every process of one boot, so the
datalogger computes an item's experiment time as the base's plus the
monotonic time since its instant, and its wall time is the datalogger's
own clock. An idle reactor has no time base: its items get wall and
monotonic time only. Experiment time is never corrected afterwards; only
the wall times of a tentative stretch are (open, 14).

**Commit checkpoints.** At `run` (first start or resume), `stop`, the
restart for a wedged script and shutdown the reactor sets `commit:
true`. The datalogger then commits that consistent state, with the
records received before the checkpoint, right away instead of at its next
interval. It is one-way: the reactor never waits for the datalogger,
and nothing answers. A commit checkpoint that can't be committed (database
busy, datalogger stopping or down) is handled like any other: its state
is committed at the next interval, by the drain, or lost with the
datalogger. Whoever needs certainty that a state is on disk asks the
datalogger with `flush` (the manager, 6.2, 6.4).

**History comes from the checkpoints.** The reactor builds no samples:
where it made a sample of the `record` variables after a successful
handler run, the checkpoint after that run takes its place. At each checkpoint
whose consistent state names an experiment (`run/experiment`) the
datalogger takes the `record` variables (`var/` keys whose metadata
says `record: true`) changed since the previous checkpoint and holds a
history row for it: one `records` row (the next `seq` of the device's
counter, the checkpoint's times, the segment and slot from the state) and
one `sample_values` row `(dev, seq, var, value)` per changed variable.
A checkpoint that changed no `record` variable gets no row and no number.
At the first checkpoint after
a new connection, and at the first one of a segment, it writes every
`record` variable, so readers always have a starting value. Readers
(`history`, the plots, the CSV export) fill forward. A variable that
changed more than once within one coalesced checkpoint keeps only its last
value in the history (at most `CHECKPOINT_DELAY` of resolution lost; handler
runs are normally much further apart).

**The datalogger keeps per device a consistent state and the updates
since the last checkpoint**, for every device, with or without an open
experiment (idle reactors, manual control). Updates go to the pending
set; at a checkpoint it merges them into the consistent state (no full
copy). It relays both, updates and checkpoints, in its stream (5.2). A new
connection drops both; the full set then follows in slices, ending with
a checkpoint. Until that checkpoint the device has no consistent state.

**At each commit** (the interval, a commit checkpoint, `flush`) it writes,
per device whose consistent state's `run/experiment` names the open
experiment, the consistent state's changed keys into the `state` table
and deletes its removed keys, in the same transaction as the events and
history rows received up to the last checkpoint; the highest `seq` among
them, the checkpoint's stamps (wall, experiment time, tentative) and the
time written go into the device's row of `state_commits`. The
first write after the device's state started over (a new connection)
replaces all the device's rows. A consistent state without
`run/experiment` (an idle reactor), or naming another experiment, is
relayed but never written, so an idle reactor never overwrites a stored
state; its events are relayed only. A crash loses at most the last
commit interval.

**The `state` table:** `state (dev, key, value, meta)`, one row per key;
`value` holds scalars as SQLite values and arrays and maps as JSON text;
`meta` the key's metadata as JSON. `state_commits (dev, seq, t_wall,
t_exp, t_tentative, written_at)`. History stays in `records` and `sample_values`, for
declared variables marked `record` only and only when they change, so
the tables aren't bloated. `query` reads the
current state with plain SQL.

| Call | Class | What |
|---|---|---|
| `event` | `OneWay` | event records (the only records on the wire), without number, device or times. On `EAGAIN` nothing was delivered: the reactor keeps the batch and retries it, holding everything behind it, so order holds. If it gives up after a few seconds it drops the batch and counts it, closes the connection, and the next connection starts with a `records_lost` event (the count, and the time range if known), then the full state and a checkpoint. From the supervisor: its `system` events, retried the same way |
| `value` | `OneWay` | changed keyed entries: a reactor's, or the supervisor's system state (no device). A `value` or checkpoint lost on `EAGAIN` closes the connection, so the datalogger never merges an incomplete set: it drops the sender's state and gets a full set (and, from a reactor, a checkpoint) on the new one |
| `checkpoint` | `OneWay` | `checkpoint(commit: bool)`, a reactor's checkpoint: everything sent before it is a consistent state, the point of the history rows; with `commit: true`, commit it now |
| `flush` | lane `store` | commit everything held now and answer when it is on disk; from the manager before it reads a resume state, after `stop` for a leave and an end (6.2) |
| `open_experiment`, `close_experiment` | lane `store` | from the manager; `open_experiment` is idempotent |
| `listen` | `Listen` | the subscription (5.2), the manager's only |
| `health` | `Inline` | from the supervisor: liveness only (incarnation, healthy); the health data are `datalogger/…` keys in its own stream |

**It runs no queries.** It stores what it gets and checks nothing
against the database. At start it reads the current-experiment pointer
(a file) and, at start and at `open_experiment`, per device in that
experiment's database the highest `seq` (to continue its counters) and
the last commit (for the `records_lost` event of a restart, 5.3); that
is its only read. `flush` is a write: before it queues
one, the dispatcher reads every connection to its current end, so the
last events and checkpoints of a reactor (a commit checkpoint sent just before
included, also from a process that has ended) are on the board when the
flush commits.

**The system state, health included,** is keyed state like a reactor's:
one small value per key, only changes sent, everything after a
(re)connect, in slices below `MAX_MESSAGE`. There is no on-demand health
call for clients: the manager answers from its stream like any other
state (`state` with no device, 6.6).

| Keys | Published by | Content |
|---|---|---|
| `hal/…` | the supervisor, from its liveness poll of the HAL's `health` (so the HAL needs no link to the datalogger) | `hal/healthy`; `hal/bus` (state, `last_error`); `hal/watchdog` (state, `stopped_reason`); `hal/slot/<slot>` (slot and executor merged: content with its `detail`, `stuck`, and `current_op`, `busy_for`, `queue_len` only while stuck); `hal/counters` (mux resets, transient errors, failed bursts, watchdog kicks), at most every 10 s |
| `system/…` | the supervisor | `system/process/<name>` (HAL, datalogger, manager: process state with `last_exit`); `system/reactor/<device>` (slot, HAL state, process state; no socket, it is derived from the device); `system/time` (clock trust); `system/alert/<kind>` |
| `datalogger/…` | the datalogger itself, into its own stream (no message) | `datalogger/experiment`, `datalogger/last_commit`, `datalogger/alert/<kind>`, `datalogger/device/<device>` (connected, `last_seq`, `committed_seq`, uncommitted) |

Every text is cut to `MAX_EVENT_TEXT` where it is made. Static
configuration is not health: backend, version, `started_at` and the
`SafetyConfig` come once from the HAL's `hal_info` (no `uptime`: it is
derived from `started_at`). The datalogger keeps the newest system state
in memory and relays it whether an experiment is open or not; it never
writes it to the database. Events worth keeping (a fault, an alert, a
reactor process restart) come as records with source `system`, committed
with the experiment when one is open and only relayed when none is.
While the datalogger is down, clients see no live health, as nothing
else live; the manager reports the datalogger down (`Datalogger {up:
false}`).

**Threads:** the dispatchers; the lane `store`; the committer; the
shutdown writer (5.3). The committer copies what it commits out of the
board under the board's lock and never holds that lock while it writes or
syncs, so `event`, `value`, `listen` and the stream never wait for the flash.

**Another writer in the way.** The manager writes metadata and runs
`query` on the same database. The datalogger's connections use a busy
timeout of 1 s. A commit that still finds the database locked fails; the
committer keeps the records on the board and tries again at the next
interval (the board grows by about 25 records per reactor and minute);
a commit checkpoint waits for that interval too, and `flush` fails with
`Unavailable` (the manager retries). A long read elsewhere doesn't block it, but
the WAL can't be checkpointed past it and grows until it ends.

### 5.2 The board and the subscription

The board is the datalogger's memory:
* per device, the uncommitted records: events and the history rows
  derived from checkpoints;
* a **window** of committed records, at least two commit intervals;
* per device, every device with a connected reactor, the whole
  consistent state, its last checkpoint and the updates since;
* the newest system state.

**A subscription is one command, then a one-way stream.** The client
sends `listen {devices: all | [..], after: {device: seq}, state: bool}`
and nothing more. The datalogger sends stream items until the client
closes the connection, or until it closes it because the client is too
slow. No reply, no request id. The items, in order:

1. **`start`**, once: the datalogger's `incarnation` (random per start);
   then one `device_start` item per device: `first_seq_held`,
   `last_seq`, `committed_seq`, connected or stale, and `covered`
   (whether the board still holds everything above `after`);
2. **the state snapshot**, if asked for: per device everything it holds
   (the consistent state, its last checkpoint, then the pending updates), and
   the newest system state;
3. **the backlog**: the records held above `after` (events as `events`
   items, history rows as `history` items), per device in `seq` order;
4. **live items**, mirroring what the senders send (`values`, `events`,
   `checkpoint`), plus what only the datalogger knows:

| Item | Content |
|---|---|
| `values` | device, changed entries, relayed as they arrive; without a device, the system state |
| `events` | device, a batch of event records in `seq` order, each with the datalogger's `seq` and times, segment and slot, split between events; without a device, the `system` events |
| `checkpoint` | device, `commit`, the datalogger's wall and monotonic time of the checkpoint, and the highest `seq` given to the device before it: the values before it are consistent |
| `history` | device, one history row value: the row's `seq`, the checkpoint's times, segment and slot, one variable and its value; relayed as the datalogger derives them at checkpoints, and in the backlog |
| `committed` | device, `committed_seq`: everything up to it is in the database |
| `connection` | device, connected or stale (its reactor's link dropped or came back); connected means the device's state starts over, and a full set and a checkpoint follow |

**Rules:**
* **Too slow:** on `EAGAIN` the datalogger closes the subscription. It
  never slows down, buffers more or waits for a subscriber. The client
  waits 1 s, then sends `listen` again with the last `seq` it got per
  device. A slow client only sees stale data for a while.
* **No livelock:** a backlog that overflows the buffer closes the
  connection too, but the client keeps what it received, so each attempt
  progresses. The backlog is small anyway: at most the window, about 400
  records or 140 KB for 8 reactors, against a 1 MiB buffer.
* **The window moved past it:** if `covered` is false, the client reads
  that device's records from the database up to `committed_seq`, then
  uses the backlog above it.
* **A new incarnation** (the datalogger restarted) means reload from the
  database; the old incarnation's uncommitted records are lost, marked
  by a `records_lost` event per device (5.3). Its numbers may be given
  again, to other rows, by the new incarnation.
* **Item size:** every item is below `MAX_MESSAGE` (4.2): `events`
  split between events, `values` between entries, a
  `history` item is one value.
* **One-off reads use the same command:** `listen`, read up to the
  backlog's end (`start`'s `last_seq`), close. The manager, as the one
  subscriber, answers its clients' one-off reads from its own
  subscription.

The datalogger encodes each item once for all subscribers.

### 5.3 Stop and restart

**On stop** (SIGTERM or EOF on the supervisor's pipe) the datalogger
commits as much as it can. After a supervisor crash every child learns
of it at the same moment, so the reactors' last events and checkpoints may
still be on their way. The datalogger:
1. commits everything it holds, with each device's consistent state;
2. hands each event batch that still arrives, and each checkpoint's
   history rows and consistent state (a commit checkpoint like any other),
   to the shutdown writer, which
   writes each in a transaction of its own (up to 64 records; with WAL
   and `synchronous=NORMAL` no fsync each);
3. when every reactor's connection has reached its end, or after 30 s,
   runs a `PASSIVE` WAL checkpoint (doesn't wait for readers, ignores
   busy) and exits.

**On restart** it reads the current-experiment pointer itself; nobody
reopens anything. Its uncommitted records are lost: for each device
with rows in the open experiment it writes one `records_lost` event,
without a count (it doesn't know it), from the device's last commit
(`state_commits`) to its start; its counters continue from the highest
stored `seq` (5.1). It calls nobody; the senders notice by themselves:
* a reactor's `ds-send` thread watches its connection: a closed peer
  reads as EOF on the `SOCK_SEQPACKET` socket, also while the reactor is
  idle. It reconnects, about once a second while the datalogger is
  down, and on every new connection sends its full state in slices, then
  a checkpoint;
* the supervisor's `sup-publish` does the same with the system state
  (`value`), without a checkpoint (it isn't stored).

Until a device's first checkpoint after the restart the datalogger has no
consistent state for it and writes nothing to `state` for it. `flush`
answers per device: committed, or no consistent state; it doesn't wait
for a checkpoint. The manager doesn't retry: it reads the stored state,
which is consistent. A device being resumed has crashed and can't
send a checkpoint anyway; what it had not committed before is lost, as in
any crash. While the
datalogger is down nobody sees live system state or health; the
manager reports it down (6.6). Joins never depend on the datalogger, except the `flush`
before a resume (6.4).

Accepted: the datalogger is a single point of data loss, up to one
commit interval of all reactors (collector proposal §6.2).

## 6. The manager

### 6.1 Interface

`chibio-manager` serves generated tarpc services (4.7) on its own tokio
runtime:
* `control.json.sock`: its own calls (6.6) and the supervisor's calls it
  forwards on demand (`rescan`, `restart_reactor`, time, `reset_*`);
  not `health` or `list_reactors`: health and the reactor list are keyed
  state in the stream (5.1);
* `hal.json.sock`: the HAL, without `health` (the supervisor's only);
* `reactors.json.sock`: every reactor, with the device as an extra first
  argument, so there is no socket per reactor and no client needs the
  reactor list to open one.

Its own cq listener, `manager.sock`, takes only the supervisor's presence
notices (6.4); its dispatcher hands them to the tokio runtime.

Forwarded calls go over a `CqMux` to the target's `.ext.sock`, with the
caller's absolute deadline. Which reactors exist the manager learns from
the presence notices. It polls nothing. The reactors' lifecycle calls
(`join`, `resume`, `run`, `stop`, `lifecycle_state`) are not exposed:
only the manager drives a reactor's lifecycle.

* **Where it runs.** The supervisor starts it as a non-RT child. While it
  is down the outside is cut off and no experiment can be created, ended
  or resumed; running reactors go on.
* **Load limits.** It runs in the web's scheduling class (nice,
  autogroup), so outside load is held back before it reaches the stack.
  Towards the stack it allows at most 30 requests in flight per target, so
  outside calls never fill a cq buffer. tarpc's 32 in flight per
  connection still applies between the web and the manager, so the web
  keeps its guards (`backend.rs`). Long polls count against these limits.
* **The urgent lane.** Switch-offs (class `safety`, and the reactor's
  stops and session releases, as marked in rpc-methods.md) bypass the
  limits and use their own cq connection per target, so they never wait
  behind a full ordinary connection. Ordinary and urgent calls are
  therefore not ordered against each other (4.8).

### 6.2 The experiment lifecycle

The current-experiment pointer (a file in the data root) is written only
by the manager. The experiment database holds a `members` table: per
chosen device, the scripts of its first start (names, paths, hashes,
which to activate) and whether it has left.

**Create**, in this order:
1. build the experiment in a temporary folder: the database, the copy of
   the library in `scripts/` (6.3), the `members` table; sync the folder
   and rename it into place;
2. set the current-experiment pointer. From here on the experiment
   exists; the remaining steps are what the manager does at every start;
3. `open_experiment` at the datalogger;
4. join the chosen devices whose reactors are present (6.4); the others
   join when their reactor appears.

`create_experiment` answers after step 3; the joins run in the
background, their errors in each reactor's status.

**Leave** (`leave_device`): mark the device left in `members`, `stop`
its reactor, then `flush`, so the device's final state is on disk when
the leave answers. **Add** (`add_device`): a new `members` row, then
the join as for a late device.

**End**, in this order:
1. write an "ending" mark into the database; from now on no reactor is
   joined to this experiment;
2. `stop` the reactor of every device (each sends its final values and a
   commit checkpoint);
3. `flush` at the datalogger, so those final states are on disk (it
   reads every connection to its end first); then `close_experiment`;
4. write the end;
5. clear the current-experiment pointer;
6. run the WAL `TRUNCATE` checkpoint, now that the datalogger has closed
   the database.

**Half-created and half-ended experiments.** If the manager dies in the
middle, it finds the remains at its next start and whenever a client
lists experiments:
* *half-created:* a temporary folder, or an experiment folder in place,
  without an end, that isn't current;
* *half-ended:* an experiment with the "ending" mark and no end, or with
  an end that is still current.

`experiments()` marks them, and the UI offers `cleanup(experiment, finish
| discard)`:
* *finish* completes the cut-off operation: steps 2–4 of create (refused
  while another experiment is current), or the remaining steps of end,
  all repeatable;
* *discard* deletes a half-created experiment. A half-ended one holds
  data, so it can only be finished, then deleted normally.

Nothing is repaired automatically. Reactors still running a half-ended
experiment go on until the user finishes it.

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
and SHA-256 (in `join`); the run configuration, sent by the reactor at
its first start as `run/config/<script>` keys, holds the same. There is no inline script source;
`chibioctl` names library paths.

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
scripts with it; the manager parses with it. The supervisor doesn't link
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
* `validate_config`: the manager checks a reactor's set of scripts
  itself with `chibio-script`, against the library before creation and
  against the experiment's copy with its hashes after. The reactor has no
  such call: the check is pure script analysis and needs no hardware.

The export (zip) contains the whole `scripts/` folder.

### 6.4 Joining and resuming the reactors

**Presence.** The supervisor tells the manager when a reactor process
starts, restarts or ends: `reactor_presence(device, present | gone)`,
one-way, no process number. On the manager's start it sends the
supervisor `presence_ping`, repeated each second until the send goes
through; the supervisor answers by sending every reactor's presence once
more. That covers notices lost while the manager was down. The manager
doesn't poll the reactors. Presence goes directly from the supervisor, so
joins never depend on the datalogger's subscription.

**On every `present` notice** the manager asks the reactor its
`lifecycle_state` and acts on what it says:
* `idle`, and the device is a member of the current experiment (not
  left, experiment not ending): `flush`, read, `join`, the resume chunks,
  `run`;
* `loaded`: `stop`, then as for `idle` (a manager that died during a
  resume leaves a reactor here);
* `running` the current experiment: nothing; the manager keeps the
  generation for later messages;
* `running` an experiment the device no longer belongs to (it left, or
  the experiment is neither current nor half-ended): `stop`;
* `idle` otherwise: nothing.

The manager acts on the reactor's answer, not on the notice, so repeated
notices are harmless. It runs one such sequence per device at a time; a
notice arriving meanwhile makes it ask again afterwards. Each message is
answered before the next is sent. When a message fails (timeout,
refused, connection lost) it asks the state again after a second and
acts on that, except after a join refused for a script error, which
waits for the next notice. On `gone` it stops working on that device.

**The resume state.** Before it reads, the manager asks the datalogger to
`flush`; that also commits the crashed process's last (commit) checkpoint,
read off its connection first. Then it reads the device's rows of the `state` table (the
`var/`, `script/` and `run/` keys; not `status/`) and sends them as
resume chunks (8): plain slices of entries, each below `MAX_MESSAGE`.
Nothing about numbers: the reactor numbers nothing, and the datalogger
continues its own counter. If the stored `run/time_base` names another
boot than the current one, it adds `run/continue_exp`, the experiment
time to continue from, from the datalogger's stamps of the device's last
committed checkpoint (in `state_commits`): that experiment time plus
the wall-clock time since its wall time if the clock is trusted now
(the manager's `system/time`) and the stamp wasn't tentative; else that
experiment time, the downtime counting as 0. A crash loses what happened since the last commit, at most
one commit interval; a script deactivated after it is active again. If the datalogger
is down the `flush` fails; the manager retries each second and the
reactor stays `idle`.

**After `run` the manager doesn't `flush`.** `run` doesn't depend on the
datalogger: the reactor sends its state with a commit checkpoint and runs.
If that state never reaches the disk (the datalogger down or busy), it
is lost like any uncommitted interval, and the next resume's `flush`
and read start from what is stored (nothing stored: a first start
again).

**A late device** joins when its reactor appears; without stored state
it is a first start.

Accepted: a crashed reactor stays `idle` until the manager rejoins it; a
badly broken manager resumes nothing, after a reactor crash or a
supervisor restart. Running reactors go on without it.

### 6.5 The database

**Two writers on the experiment database:** the datalogger (records,
the `state` table) and the manager (creation, notes, names, `members`, the
ending mark, the end; and `query`). SQLite serialises them. The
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
`add_device`, `leave_device`, `cleanup`, `delete_experiment`,
`set_notes`, `set_name`), queries (`sysconfig`, `scripts`,
`experiment_scripts`, `experiment_config`, `experiments`, `experiment`,
`current_experiment`, `experiment_state`, `state`, `history`,
`records`, `export`, `watch_next`, `query`) and the forwarded calls.

**The live state is the manager's.** Like the datalogger, the manager
keeps per device a consistent state and the updates since the last
checkpoint, built from its subscription alone: on (re)subscribing it gets
everything the datalogger holds, then the changes. Updates go to the
pending set; at a `checkpoint` item it merges them in. A `connection` item
(connected) starts a fresh pending set for the device; at its first
checkpoint that set replaces the device's state, keys not in it removed.
**Clients only ever see consistent states**: live updates appear at
checkpoints, at most `CHECKPOINT_DELAY` late. The database is for resume and
history, not for the live state.

**`state(device, prefix) -> Vec<Entry>`** answers a consistent snapshot
of the device's keys under `prefix` (`var/`, `script/<script>/`, `""` for
all), metadata included; with no device, the system state, health
included (`hal/`, `system/`, `datalogger/`). It is the only call for current values; there
is no `variables` or `script_state`. The reactor has no such call
either: a full variable snapshot was by far the largest message on the
queue (14 KB for 60 variables), a script's memory has no bound on its
number of keys, and both kept a real-time process busy for a display.
Accepted: while the datalogger is down, clients see no current state,
as for everything else live.

**`history` is paged:** each answer holds at most one page (a number of
points) and a cursor for the next. All pages of one query share the
first page's bucket grid and `last_seq` (the datalogger's numbers, 5.1),
so they join without overlap and `watch_next` continues after that
`last_seq`. A variable has a row
only where it changed (5.1), so `history` fills forward: a bucket
without a row carries the last value before it, and the first page
starts from the last row before its range. The CSV export fills
forward the same way.

**Live data: `watch_next(cursor, filter, max_wait) -> {items, cursor} |
reload`**, a long poll, since tarpc has no server-side streams. The
manager is the datalogger's one subscriber and keeps a window of recent
items (event records, history rows, committed, connection, system, and
one `state` item per checkpoint: the checkpoint's `seq` (the highest number
before it) and times and the
device's entries changed by it, removed keys without a value), plus the presence notices and whether its subscription is up
(`Datalogger {up}`). It holds nothing per client.
* *The filter:* a set of (device, key prefix); empty means everything.
  `state` items are cut to the entries under a prefix of their device;
  records, history rows, committed and connection items pass for a device in the
  filter; system, presence and datalogger items always pass. The prefix
  is the only filter kind for now.
* *A fresh cursor* first gets the consistent state under the filter,
  metadata included, then the items after it, so a client needs no
  separate `state` call to start watching.
* *The cursor:* per device the last `seq` delivered (the datalogger's
  numbers); a counter over the
  window's items; the manager's epoch (random per start); the
  datalogger's incarnation. It continues where `history` or the last
  batch ended, so committed and live data are joined in one place.
* *Reload:* a cursor older than the window, or with another epoch or
  incarnation, gets `reload`: the client reads `history` from its
  per-device `seq`s and starts again with a fresh cursor.
* *`max_wait`* is at most 10 s, well below the call's deadline, so an
  empty poll ends with an answer, not a timeout.

## 7. The supervisor

The supervisor starts, stops and watches the processes (HAL, reactors,
datalogger, manager), as design.md §5.2 describes (back-off, liveness
polls, `force_release` before a reactor respawn), and keeps the clock
trust. It holds no experiment state: no joins, no stored state, no
lifecycle. It starts a reactor process for every present device. It
never calls the manager and never waits on it. Nobody polls it: it
publishes the system state, health included (`hal/…` from its liveness
poll of the HAL, `system/…` its own), and serves only the few calls the
manager forwards (`rescan`, `restart_reactor`, time, `reset_*`).

**Presence notices** (`sup-presence`): at every start, restart and end of
a reactor process, one-way and non-blocking. If a send fails (manager
down, `EAGAIN`) it tries again about once a second until it goes
through. Only the newest state per device matters, so pending notices
are coalesced. One thread on one connection, so they arrive in order. On
`presence_ping` it sends every reactor's presence once more, with the
same retry.

**System state** (`sup-publish`): `value` and `event` to the datalogger
(5.1), without a device and without checkpoints, one-way and non-blocking;
the supervisor never waits on the datalogger.

**Children die with it**, also outside systemd, through a pipe. Not
`PR_SET_PDEATHSIG`: it fires when the *thread* that started the child
exits, and the supervisor starts children from several threads.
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
On SIGTERM the supervisor stops the children in order: the manager; the
reactors (each sends its final values and a commit checkpoint); the datalogger; the
HAL (all-off, watchdog low). Then it exits.

**A supervisor death restarts the whole stack.** The children shut down
through the pipe; outside systemd the new supervisor first terminates
the holders of the stack's lock files. There is no adoption. The new
supervisor starts the processes; the new manager's ping brings every
reactor's presence, and it joins and resumes them from their stored
state. Because the HAL stops too, the watchdog pin stops toggling:
a supervisor death is a power cycle of all reactors, followed by
boot-wait, scan and re-initialisation, and the stirrer goes through its
spin-up again. Accepted: a crash of the small supervisor is not expected,
the cut lasts seconds, and after something that odd a harder reset is
welcome. This is the one deliberate exception to "no new power cuts".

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
  so it never repeats across manager restarts. It fits one message: at
  most `MAX_SCRIPTS_PER_REACTOR` (16) scripts, and the manager checks
  the encoded size of the set before it builds the experiment (4.2).
* **`resume(experiment, generation, index, entries)`**, in `loaded`: one
  chunk of the stored state, a plain slice of its entries. The reactor applies nothing
  before `run`. Several chunks keep each message below `MAX_MESSAGE`
  (4 KiB) with any amount of state; each holds at least one entry.
* **`run(experiment, generation, chunks)`**, in `loaded`: refused,
  staying `loaded`, unless every chunk from 0 to `chunks - 1` arrived
  exactly once; the manager then sends `stop` and starts over. With
  `chunks = 0` it is a first start: its state, the run configuration
  (`run/config/<script>` keys), `run/experiment` and `run/generation`,
  and a commit checkpoint, then the scripts to activate start. Otherwise it
  restores from the keyed map of all chunks (active scripts, their
  fields, timers, last runs, variables, the run configuration), sets
  `run/experiment`, `run/generation` and its time base (below), and
  sends its state and a commit checkpoint. `run` doesn't wait for the datalogger and doesn't
  depend on it (6.4).
* **`stop(experiment, generation)`**, from any state: from `running` its
  last values and a commit checkpoint first; then every script
  thread shut down, manual sessions ended, leases released (outputs off),
  state reset (`run/experiment` and `run/generation` removed): `idle`. In `idle` it answers `Ok`.
* **`lifecycle_state()`**, `Inline` (a snapshot under a leaf lock, never
  the lifecycle lock): phase, experiment, generation.

**Experiment time** is the reactor's `now()` and the time of its timers,
on `CLOCK_MONOTONIC`; the reactor has no wall clock and no clock trust
(scripts get `now()` only, controlscripts.md 5.1). A first start sets
`run/time_base` to experiment time 0 at the current monotonic instant
and boot, segment 0. A resume within the same boot (the stored base
names the current boot ID) keeps the stored base, so experiment time
continues exactly across a reactor restart. A resume after a reboot
starts a new segment (`run/segment` plus one) with a new base at the
experiment time the manager gives in `run/continue_exp` (6.4).

**The generation check.** Every message but `lifecycle_state` carries
the experiment and the generation; one that doesn't match what the
reactor holds is refused, so a delayed message from an earlier join, or
from a manager before its restart, can't act.

**Values are small.** One value (a variable's value, or one field of a
script's `persist` or `state`) encodes to at most `MAX_VALUE_BYTES`,
2 KiB. It is refused where it is set: `set_value` and `manual_set`
refuse a larger one, and a script that writes one gets a script error;
a script that needs more memory splits it over several fields. Keys
are at most `MAX_KEY_BYTES` and a key's metadata texts at most
`MAX_META_TEXT`, both checked when the script loads. Timers, last runs
and the status are small by their shape, one key each (the status one
key per part, per script where it lists scripts). So one entry is at
most about 3.1 KB, and chunks and `value` slices split only between
entries and always hold at least one (4.2).

**One keyed view, own structures.** The runtime keeps its own
structures (the variable store, each script's state committed per
handler run, the timers); there is no internal merge of them. It
exposes them as one keyed view (5.1) for publishing and restores from
one keyed map at `run`. Writes from outside (`set_value`,
`manual_set`) reach only the keys writable today; script fields,
`run/…` and `status/…` are read-only from outside.

**Checkpoints are the reactor's job** (5.1). It publishes every key that
changed: variables, script fields, the run part, the status, whatever
their `record` flag. After the updates that follow a handler run, an API
write, a manual change or an activation, and before any further update,
it sends a checkpoint, coalesced, at the latest `CHECKPOINT_DELAY`
after the first change. The state as a whole is not bounded by one
message.

**No samples.** The reactor builds no sample records: the checkpoint after
a handler run takes the place of the sample of the `record` variables it
used to make, and the datalogger derives the history rows from it
(5.1). `record` only says which variables get history rows; it changes
nothing in what the reactor streams, checkpoints or shows. Its `event`
messages carry event records only.

**A datalogger restart** is seen by `ds-send` at once, as EOF on its
connection, also while the reactor is idle. It reconnects (about once a
second while the datalogger is down) and on every new connection sends
its hello, a `records_lost` event if it dropped events since the last
connection, its full state in slices, then a checkpoint (5.3).

**Commit checkpoints** (`run`, `stop`, the restart for a wedged script,
shutdown): the reactor sends the checkpoint with `commit: true` and goes on;
it never waits for the datalogger (5.1). Durability, where needed, is
the manager's `flush`.

**No database.** The reactor links no SQLite and never opens the
database, not even read-only. It gets script paths and hashes in `join`,
the stored state in `resume`, and asks the datalogger for nothing. It
numbers and timestamps nothing it sends (5.1).

**Its last messages** at shutdown are its final events and values and a
commit checkpoint. It then closes the connection. If the datalogger is
already stopping, its drain handles the checkpoint like any other (5.3).

## 9. The web and `chibioctl`

### 9.1 The web

* **Only through the manager**, over the generated tarpc client; the
  HTTP routes and the SSE events to the browser (`reactor`, `vars`,
  `values`, `updates`, `gone`) stay as they are. It links neither SQLite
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
  supervisor (nothing gains from moving it). Non-RT. When the manager is
  down it shows that and retries.

### 9.2 `chibioctl`

`chibioctl` talks only to the manager: `history` (paged), `records`,
`updates`; `watch` (a loop of `watch_next`); `db query` (6.5);
`cq-decode` (MessagePack to JSON, for captures). When the manager is
down it can't reach the stack; there is no `--direct` mode.
`chibio-hal-client` talks to the HAL over cq, for diagnosis.

**Offline mode.** `export`, `db query`, `experiments`,
`experiment_state`, `history` and `records` must work without the stack,
for example after a crash or on a copied data folder. `chibioctl --offline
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
* in the HAL, `hal-safety` at or above the watchdog and the executors;
  the HAL's `cq-dispatch` above every reactor thread, so a reactor can't
  starve the HAL's intake; `cq-dispatch-ext` at normal priority;
* then the supervisor's monitoring, then the reactors' RT threads;
* **script threads may run RT under a budget** (priorities report §6.7,
  device test §6.8). Before any thread goes RT the reactor sets
  `RLIMIT_RTTIME` (soft: the budget, e.g. 20 ms; hard: a backstop, e.g.
  1 s) and installs a `SIGXCPU` handler.
  - At the soft limit the handler demotes the calling thread to
    `SCHED_OTHER`, resets the soft limit (the kernel raises it by 1 s per
    `SIGXCPU`, up to the hard limit) and sets a flag; another thread logs
    the demotion and counts it in the script's status. A script stuck in a
    loop then runs as an ordinary thread and can't starve the non-RT
    processes.
  - **Re-promotion:** not before about a minute after the demotion, and
    only at the end of a handler run, just before the thread blocks for
    its next event. The kernel resets the RT time counter only when the
    thread wakes as an RT thread, not on `sched_setscheduler`, so a
    promotion while it runs would fire `SIGXCPU` again at the next tick.
  - **At the hard limit** the kernel kills the reactor process. The board
    has one CPU: if a demotion failed, a thread spinning at RT priority
    would livelock the system. The supervisor restarts the reactor (with
    its back-off) and the manager joins and resumes it from its stored
    state.
* the supervisor judges the non-RT children by their exit or a much
  longer health timeout (4.5);
* **no priority inversion on the control path:** RT processes wait only
  on RT processes there, and every RT process logs through the
  non-blocking `tracing` writer, which drops lines (and counts them) when
  its buffer is full. The reactor never waits on the non-RT datalogger:
  everything it sends there is one-way, commit checkpoints included;
* the kernel's RT throttle (`sched_rt_runtime_us`) stays, so sshd and the
  way out stay alive.

## 11. Failure modes and recovery

| What fails | What happens | Recovery |
|---|---|---|
| a reactor process dies | its leases are force-released (outputs off) | the supervisor restarts it and sends a presence notice; the manager flushes, joins and resumes it from its stored state; the datalogger's numbers continue for the device. Lost: what happened since the last commit (at most one commit interval); updates after the last checkpoint are never stored |
| a reactor's dispatcher hangs | `ping` times out | the supervisor restarts it (design.md §5.2), then as above |
| a script spins at RT priority | demoted at the soft `RLIMIT_RTTIME` limit; if that fails, killed at the hard limit | promoted again after about a minute; after a kill, restart, join, resume |
| a reactor dies while `loaded` or mid-resume | — | restarted `idle`; joined and resumed afresh |
| the HAL dies or hangs | outputs off through the watchdog and lease expiry, as today | the supervisor restarts it; the reactors recover as today |
| the supervisor dies | every child shuts down through the pipe; the HAL switches off and the reactors lose power (accepted, 7) | the whole stack restarts; the manager's ping brings the presence; every member reactor resumes from its stored state |
| the manager dies or hangs | outside cut off; no create, end or resume; running reactors go on | the supervisor restarts it (non-RT: by exit or the long timeout); its ping brings the presence; `running` reactors are left alone, a `loaded` one gets `stop` and a fresh join; half-created or half-ended experiments are marked for `cleanup` |
| a reactor restarts while the manager is down | it stays `idle` (accepted) | the notice is retried each second; joined after the manager's start |
| the datalogger dies | its uncommitted records and states are lost (at most one commit interval), marked at its restart by a `records_lost` event per device, without a count; no live system state; commit checkpoints lost like any item; `run` and `stop` go on; resumes, leaves and ends wait (`flush` retried) | the supervisor restarts it; it reads the pointer itself; subscribers see a new incarnation and reload; the reactors' `ds-send` and the supervisor's `sup-publish` see EOF, reconnect about once a second and re-send their full state, a reactor's ending with a checkpoint; the manager's live state for a device is replaced at its first checkpoint; nothing stored for a device before that checkpoint, `flush` reports it and the manager resumes from what is stored |
| a reactor's `event` send fails for a few seconds (`EAGAIN`) | the batch is dropped and counted; the connection is closed | on the new connection a `records_lost` event with the count, then the full state and a checkpoint |
| the datalogger is stopped | the last events and checkpoints, commit checkpoints included, written as they arrive, up to 30 s | — |
| the database is busy (manager write, `query`) | commits fail after 1 s, commit checkpoints included; `flush` `Unavailable`; the board grows | the committer retries at the next interval; the manager retries `flush` |
| a cq send finds a full buffer | request: `Unavailable`, not delivered; reply or stream item: the connection is closed | the client reconnects; a subscriber re-sends `listen` with its last `seq`s |
| a stale "on" arrives after a newer request | dropped if expired; refused by the per-lease number | — |
| a stale "off" arrives after a newer "on" | applied (the safe direction) | the reactor's next request |
| a script copy is missing or altered | the join is refused; the reactor stays `idle` with the error in its status | by hand; the manager doesn't retry the join |
| a deployment mismatch | the hello is refused and logged | redeploy |
| a message above `MAX_MESSAGE` (4 KiB) | can't happen by construction (4.2); if a bound is missed, `TooLarge`: a request is not sent, a reply becomes an error reply, a one-way message or stream item is dropped like an `EAGAIN` (the connection closed) | fix the bound; the size test (13) catches it before |

## 12. Costs and trade-offs

* **We own the protocol.** tarpc gave framing, request ids, deadlines,
  limits, cancellation and reconnects, tested by others. Now each corner
  needs our tests: replies after close, `EAGAIN` on each side, hello
  mismatches, reconnects, fairness, draining, fd lifetimes. `chibio-cq`
  is about 2500 lines plus about 300 for the macro, with tests of about
  the same size, against about 1800 lines of tarpc glue in `chibio-rpc`.
* **Two transports**, cq inside and tarpc outside, joined by one table
  per service. Each type is encoded in two formats; the round-trip tests
  cover both, including floats JSON can't carry.
* **`EAGAIN` closes connections.** A stalled server no longer builds up a
  queue that drains later: a slow client loses its connection when a
  reply finds the buffer full, a slow subscriber its subscription. Call
  connections hold one call at a time, so they are hardly affected, but
  every closed connection makes the outcome of its pending calls unknown.
  The lock-up tests must show this causes no storms of reconnects or
  failed script actions.
* **One dispatcher per listener** is a single point of slowness: a
  blocking `Inline` handler stalls the listener. Hence the strict rules,
  the debug assertion and the supervisor's liveness polls.
* **Fewer ordering guarantees between callers:** a reactor's threads have
  about ten connections instead of one shared. The adapters are
  unaffected (`StepLock`).
* **Lanes queue.** A method on the wrong lane is a new way for a stop to
  be delayed, so the classification is part of the contract.
* **More processes:** the datalogger and the manager, about 3–5 MB RSS
  each on a 483 MB board, two more binaries in the small flash (about
  1 GB free), two more crash scenarios.
* **An extra hop** for the web's commands (web → manager → reactor),
  estimated +0.5–1 ms on the device; invisible next to HTTP.
* **Messages above 4 KiB fail**, and a message can fail for lack of
  kernel memory (`ENOBUFS`). Large payloads go through the database or are
  sliced. Every message type needs a bound (4.2): values, keys, metadata
  texts, detail and event texts, scripts per reactor, lease holder
  names, completions per `wait_events`; a script hits some of them as
  load or script errors.
* **Captures are binary** (`chibioctl cq-decode`).
* **Thread-local connections** close with their thread; this affects only
  script and measure threads, which live for minutes or more.
* **A long transaction outside the datalogger** (manager writes, `query`,
  history reads) makes its commits fail busy or grows the WAL.
* Accepted: **a supervisor death is a power cycle** of all reactors (7).
* Accepted: **the manager is on the path to resuming experiments** (6.4).

What it gains: no tokio or JSON on the control path; at most one thread
hand-off per side (dispatcher to executor) instead of three or four;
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

In this intermediate state the HAL, reactors and supervisor still serve
tarpc, the supervisor runs the experiment lifecycle and links SQLite and
Rhai, reactors read script hashes and their resume state from the
database (`open`), and the web and `chibioctl` read SQLite and subscribe
themselves. **WP0b**, the phase B method tables, is signed off.

### Phase B

**WP3 HAL on cq.** Opus.
* `HalCore`: the per-lease sequence number with the lease-holder check
  (4.8); the completion forms (4.6), re-routing from the job, the
  synchronous wrappers on the `Clock`; `wait_events` with `Responder`s in
  the `EventHub`, expiring on `hal-safety`; the explicit deadline; the
  join counter for `all_off`, `all_off_everywhere` and `release`.
* `chibio-hal`: `serve_hal` over cq with both listeners; start-up and
  shutdown order unchanged; `chibio-hal-client` over cq.
* Tests: the HAL stopped with an expired "on" and an "off" buffered on
  one connection: on resume the "on" is dropped and the "off" applied; a
  switch-off sent on a fresh connection to a stopped HAL is applied on
  resume; a switch-off (`set_outputs` all 0, `run_pump` duration 0,
  `stop_pumps`, `release`) is never refused as stale.
* The HAL's message bounds (4.2): `wait_events` answers at most 16
  completions; lease holder names at most 64 B (`acquire`); texts cut to
  `MAX_EVENT_TEXT` where made; at most 16 active faults; `health`
  trimmed (5.1) and paged by slot, for the supervisor only; `hal_info`
  with the static configuration. Its
  size test (below, "Message sizes") for every HAL message, asserting
  4 KiB already while the transport still allows 64 KiB.
* Done when: `chibio-hal` tests (`server_sim.rs`) and hal-core tests pass,
  the virtual-clock tests included; the lease-holder check is written
  down, the manager's forwarding included.

**WP13a the small supervisor.** Opus. After WP0b, before WP6.
* Adoption removed; `RuntimeDirectoryPreserve` goes.
* The pipe (7): `pipe2(O_CLOEXEC)`, fd 3, a watcher thread in each child
  independent of its dispatcher.
* The unit: `KillMode=mixed`; stop order manager, reactors (final
  updates and checkpoint), datalogger, HAL; the web stays its own unit.
* The datastore renamed `chibio-datalogger`, with its stop sequence
  (5.3); the reactor's final values and a commit checkpoint as its last
  messages.
* Health as keyed state (5.1): the supervisor publishes `hal/…` (from
  its liveness poll of the HAL's trimmed, paged `health`) and
  `system/…`, the datalogger its `datalogger/…` keys into its own stream;
  counters at most every 10 s; texts cut to `MAX_EVENT_TEXT`. The
  supervisor's `health` and `list_reactors` go, and so does
  `SystemHealth`; the datalogger's `health` is liveness only; the HAL's
  `hal_info` (static configuration) is new, and the reactor reads
  `started_at` and the `SafetyConfig` from it. `flush` lists capped; the
  `Start` item split into `DeviceStart` items. Their size tests (below),
  asserting 4 KiB already.
* No experiment state in the supervisor's process management; a reactor
  process for every present device. Its phase A experiment code
  (lifecycle, SQLite, Rhai) stays only as the interim caller of the
  reactors until WP13b moves it to the manager and deletes it.
* The presence notices and `presence_ping` (7); the system state via
  `sup-publish` (5.1) as `value` and `event` without a device, health
  included; `publish_system` goes.
* Non-RT children judged by exit or the long health timeout.
* Tests: supervisor `SIGKILL`ed: every child exits through the pipe, the
  HAL switches off first, the stack comes back; notices against a fake
  manager listener: one per start, restart and end, in order; with the
  listener absent nothing blocks and the newest state per device arrives
  within about a second once it appears; a ping brings every reactor's
  presence; with the datalogger absent `sup-publish` never blocks, and
  the full state arrives once it appears; a fault published with no
  experiment open is relayed and not stored, with one open it is
  committed; the datalogger stopped under load (8 simulated reactors
  appending): nothing that reached it before the end of its stream is
  lost, and it exits within the bound; a commit checkpoint during the drain
  is written by the shutdown writer.
* Done when: these tests and the supervisor's and datalogger's existing
  tests pass on the host.

**WP6 reactor and supervisor on cq.** Opus. After WP13a, alongside WP3,
against a fake HAL until WP3 lands.
* Reactor: `HalClient` and `SupervisorClient` over cq; `serve_reactor`
  over cq with its classes and lanes, replacing the `api-hal` threads and
  the `off_runtime` helper; signals without tokio.
* Supervisor: its server (lane `api`) and clients over cq.
* Done when: `chibio-control/tests/rpc.rs` and the supervisor unit tests
  pass.

**WP12 `chibio-script`.** Opus. Before WP7. The Rhai engine and the
loader of a script's top level move out of `chibio-control`; the
reactor's behaviour is unchanged (its script tests pass unchanged). The
manager's `scripts()`, `experiment_scripts()` and the experiment's
creation use it (the supervisor until WP13b). Measure the manager's
binary size with Rhai.

**WP7 manager.** Opus. After WP2 and WP12.
* `chibio-manager`: the generated tarpc servers over `CqMux` clients for
  the HAL, the reactors and the supervisor's remaining calls;
  `reactors.json.sock` with the device argument; `sysconfig` and
  `experiment_config`; the in-flight limits and the urgent lane; the
  absolute deadline from the tarpc request; started by the supervisor as
  a non-RT child.
* The web and `chibioctl` point at the manager's sockets for commands;
  their routes are unchanged.
* Tests: `chibio-web/tests` against fakes served over cq through the
  manager; the manager stopped (`SIGSTOP`) with a `manual_set` buffered:
  it expires; the manager killed while the web streams.

**WP13b the experiment lifecycle in the manager.** Opus. After WP6 and
WP7.
* Create, leave, add, end, notes, names, delete, export, lists,
  `experiment_state` in the manager (6.2); the pointer; `members` and the
  ending mark.
* The reactor's state machine (8): `join`, `resume`, `run`, `stop`,
  `lifecycle_state`; the generation check; `run` refused unless every
  chunk came exactly once; the commit checkpoints at `run` and `stop`, the
  first start's `run/config/<script>` keys; `flush` after `stop` in
  leave and end.
* In the manager: the presence listener, the start ping, the state query
  and what follows (6.4); `flush`, the device's `state` rows, sent as
  chunks of entries below `MAX_MESSAGE`;
  `stop` for leave and end; one sequence per device, retried on failure.
* `MAX_MESSAGE` becomes 4 KiB in `chibio-cq` here, once everything
  fits: phase A's full `VarSnapshot` and `StatePublish` would not, so the
  constant can't change earlier. The bounds (4.2): `MAX_VALUE_BYTES`
  (2 KiB) refused by `set_value` and `manual_set`, a script error for a
  script that writes one; `MAX_KEY_BYTES` and `MAX_META_TEXT` checked
  when a script loads; `MAX_EVENT_TEXT` cut where an event or error text
  is made; `MAX_SCRIPTS_PER_REACTOR` and the encoded size of a script
  set checked by the manager (`validate_config`, create, `add_device`).
* **Message sizes** (with WP3 and WP13a for their parts): one test in
  `chibio-cq` per message type that travels on the queue (requests,
  replies, one-way messages, stream items), building the largest value
  the bounds allow and asserting that its encoded size with the header
  is at most `MAX_MESSAGE`; slices and chunks with the largest entry;
  the table in 4.2 is updated with the measured sizes.
* The keyed state (5.1): `Entry {key, value, meta}` with the key
  namespaces `var/`, `script/`, `run/`, `status/`; every timer, last run and
  active script its own key; values any plain
  data, passed through unchanged; metadata in the first set and on
  change. The reactor's keyed view over its own structures and its
  restore from one keyed map (8); `set_value` and `manual_set` only on
  the keys writable today.
* The full state as slices on a new connection, for the reactors and the
  supervisor; the datalogger drops a sender's state when its connection
  is new.
* Checkpoints (5.1, 8): after each handler run's, API write's or
  activation's updates, also while idle, coalesced, at the latest
  `CHECKPOINT_DELAY` after a change; `checkpoint(commit)` with nothing else;
  experiment, generation, segment, slot and time base as `run/` keys;
  the datalogger's
  consistent and pending state per device, merged at a checkpoint, relayed
  with the checkpoints. The senders number, stamp and name nothing: the
  device from the hello, order from the connection, the datalogger's
  per-device counter (continued from the database at its start) and its
  timestamps at reading, experiment time from `run/time_base`; the
  reactor's `records_lost` event after it dropped events; the
  datalogger's after its restart. The reactor's `seq`, `run/next_seq`,
  `run/last_flushed_seq` and the datalogger's gap and duplicate checks
  go.
* Script time (controlscripts.md 5.1, 8 here): the runtime gives scripts
  `now()` only, experiment time on `CLOCK_MONOTONIC` from
  `run/time_base`; `wall_now()`, `clock_confirmed()` and
  `info.dt_reliable` go, and with them the reactor's wall clock, its
  clock trust (no `time_status` polling), its segment decision by clock
  and its clock correction (`run/elapsed_s`, `run/last_commit_wall`,
  `run/segment_tentative`, `run/unresolved/…` go). A resume in the same
  boot keeps the base; after a reboot a new segment from the manager's
  `run/continue_exp`. `info.dt`, `missed` and `first` stay. The one-way methods `event` (formerly `append`),
  `value` (formerly `publish` and `publish_system`) and `checkpoint`
  with its `commit` flag; `commit`, `ForcedCommit` and `CommitReport`
  go.
* History from checkpoints (5.1): the reactor's sample building goes
  (`event` carries events only); at each checkpoint of a running reactor the
  datalogger derives a `records` row and one `sample_values` row per
  `record` variable changed since the previous checkpoint, every `record`
  variable at the first checkpoint after a new connection and of a segment;
  `history` items in the stream; `chibio-store-read`'s history and the
  CSV export fill forward.
* The database (5.1): the `state` and `state_commits` tables replace the
  checkpoint blob; at each commit the changed keys written and the
  removed ones deleted, with the events and history rows received up to
  the checkpoint, only for the experiment `run/experiment` names; the first write after a new connection replaces the
  device's rows; `sample_values` only for `record` variables, a
  non-scalar value logged and left out. The reactor's separate
  checkpoint data, dirty flag and checkpoint timer go;
  `experiment_state` reads `state`.
* Half-created and half-ended detection; `cleanup(finish | discard)`.
* The WAL `TRUNCATE` at the end, after the datalogger closed.
* The supervisor loses SQLite, Rhai and its lifecycle code; measure its
  binary size and RSS before and after.
* Tests:
  - a reactor killed while `running`, while `loaded` and mid-resume: it
    comes back `running` from its stored state, its records numbered on
    by the datalogger;
  - the manager killed mid-resume: at its restart the reactor left
    `loaded` gets `stop` and a fresh join; running reactors are left
    alone;
  - the manager killed after each step of create and of end: the next
    start finds and marks the experiment, joins nothing for a half-ended
    one, and both clean-up actions work;
  - presence lost while the manager is down: a reactor restarted
    meanwhile is joined after the manager's start ping;
  - a late device: joined as a first start when its reactor appears;
  - the supervisor killed during an experiment: after the restart every
    reactor resumes from its stored state;
  - a resume larger than 4 KiB arrives in chunks and is restored
    exactly; a missing or repeated chunk makes `run` refused, and the
    manager starts over;
  - a delayed message with an old generation is refused;
  - a value above `MAX_VALUE_BYTES` is refused by `set_value`,
    `manual_set` and a script's write;
  - a reactor killed between an update and its checkpoint resumes from the
    previous checkpoint's state;
  - a state larger than 4 KiB is published in slices, stored and
    resumed exactly, script fields with arrays and maps included;
  - a timer's key is removed when it fires, in the datalogger and, after
    the next commit, in `state`;
  - a deactivation sends the reset `state` fields and `persist: false`
    outputs; a resume restores no `status/` key;
  - `set_value` sets a script field and a `run/` key, refuses an actuator
    variable (use `manual_set`) and a `status/` key;
  - a checkpoint follows a change within `CHECKPOINT_DELAY`, also while idle; an
    idle reactor's state is relayed and never written to `state`;
  - a `record` variable with a non-scalar value: the error logged, the
    other variables' rows stored;
  - a `record` variable that didn't change between two checkpoints gets no
    new row; `history` and the CSV export fill it forward; the first
    checkpoint after a new connection, and the first of a segment, write
    every `record` variable;
  - a variable without `record` is streamed, stored in `state` and
    resumed like any other, and gets no history row;
  - a checkpoint that changed no `record` variable gets no row and uses no
    number;
  - events dropped by the reactor (an `event` send given up) are
    reported by a `records_lost` event with their count on the next
    connection;
  - rows numbered by the datalogger continue after its restart, above
    every stored `seq`, and a `records_lost` event marks each device's
    lost interval;
  - events and history rows are written in the order the reactor sent
    them, with the datalogger's times; an item's experiment time follows
    `run/time_base`; an event and a checkpoint after a `run/segment`
    change carry the new segment; wall times are tentative while the
    clock isn't trusted;
  - a reactor killed and resumed within one boot: `now()` continues
    exactly (no gap, no new segment); a resume with another boot ID
    starts a new segment at `run/continue_exp`: the last committed
    checkpoint's experiment time plus the wall-clock downtime with a
    trusted clock, plus 0 without;
  - a checkpoint from an idle reactor (no `run/experiment`) and one naming
    another experiment are relayed, never written;
  - a value of 2 KiB plus one byte, a key of 129 B and metadata texts
    over 512 B are refused (the latter two as script load errors); a
    script set over 16 scripts, or too large to encode, is refused by
    `validate_config`;
  - the message size test above passes at 4 KiB; a `checkpoint` is
    about 5 B;
  - the datalogger killed and restarted while the reactors are idle:
    every reactor re-sends its full state and a checkpoint within about 1 s
    of the restart, and the next commit writes a consistent state;
  - `flush` before a device's first checkpoint after a datalogger restart
    reports no consistent state for it, and the manager resumes the
    device from its stored state;
  - the datalogger restarted in the middle of a reactor's full set: it
    drops the partial set, gets a full set and a checkpoint on the new
    connection, and stores nothing from the partial one;
  - a `value` lost on `EAGAIN`: the connection is closed and the stored
    state never holds an incomplete set;
  - a commit checkpoint is committed at once, without waiting for the
    interval; `run` and `stop` succeed with the datalogger down; a
    `flush` after `stop` has the final state on disk;
  - the datalogger down at a resume: the manager retries `flush`, the
    reactor stays `idle` until it works;
  - a reactor killed at the `RLIMIT_RTTIME` hard limit (a spinning script
    with the demotion disabled, WP14): restarted, rejoined and resumed
    from its stored state.
* Done when: these tests and the full-stack tests (`full_stack.rs`, with
  the experiment calls on the manager) pass on the host.
* Scripts lose `record(map)`: history comes only from variables declared
  with `record: true`, written at checkpoints. controlscripts.md loses the
  call; the standard scripts change: `od.rhai` exports the raw reading,
  the calibration's zero and true OD as recorded variables;
  `legacy_control.rhai` drops `record_cycle()` and marks the variables of
  its cycle row `record: true`. The legacy CSV's row layout isn't kept:
  the rewrite replicates legacy's control, not its output files.

**WP13c live data, reads and the clients.** Opus for the manager, Sonnet
for `chibioctl`. After WP13b.
* The manager as the datalogger's one subscriber; `watch_next` with its
  window and cursor; `System` items from the datalogger's device-less
  `values` and `events` items, `Datalogger {up}` when the
  subscription breaks or comes back; `open` and the `Gone` item removed
  from the datalogger.
* The live state in the manager (6.6): consistent state and pending
  updates per device, from the subscription alone; `state(device,
  prefix)`; `watch_next` with its (device, prefix) filter, one `state`
  item per checkpoint, a fresh cursor starting with the filtered state.
  `variables` and `script_state` go; the web and `chibioctl` use
  `state`.
* `history` (paged), `records`, `query`.
* The web on the manager only (9.1): no SQLite, no cq client; plots skip
  (and log) non-scalar values, as does the CSV export, and fill forward
  (history rows only where a value changed, 5.1); `history` items in
  `watch_next`.
* `chibioctl` on the manager only, and the offline mode (9.2).
* Tests: `watch_next` across a datalogger restart (reload), a manager
  restart (reload), a cursor older than the window (reload), an empty poll
  (answer before the deadline); system state as `System` items and the
  datalogger down as `Datalogger {up: false}`; many web clients' long
  polls against the in-flight limit; offline mode refused while the stack
  runs; the manager never exposes a state between an update and its
  checkpoint (`state` and `watch_next`); a live change appears within
  `CHECKPOINT_DELAY`; a filter by prefix passes only its keys; a datalogger
  restart replaces the device's state at its first checkpoint, removed keys
  reported; an idle reactor's state is visible.
* Done when: these tests, `chibio-web/tests` and the browser app pass;
  the browser app is checked by hand in the preview with the simulator
  stack.

**WP14 real-time priorities.** Opus. After WP3, WP6 and WP13c. The rules
of section 10.
* Tests: a script stuck in a loop is demoted after its budget, shows the
  demotion in its status, and is promoted again only after about a
  minute, at the end of a handler run; with the demotion disabled, a
  spinning script is killed at the hard limit and the reactor comes back
  through restart, join and resume; the non-RT processes keep running
  meanwhile.

**WP9b stack tests.** All T2 suites again. New lock-up cases: `SIGSTOP`
of the HAL with full buffers; `SIGSTOP` of a reactor while the HAL
replies to it (`EAGAIN`, closed connection, reconnect without a storm); a
reactor with a long `manual_measure` while a stop arrives; `SIGSTOP` of the
manager and of the datalogger under RT load: not killed in a loop.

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
  against JSON CPU for `VarSnapshot` and records. Its numbers replace the
  host estimates.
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
         ┌─► WP3 ───────────────────────────────────────┐
WP0b ────┼─► WP13a ─► WP6 ─┐                            ├─► WP14 ─► WP9b, WP11b ─► V3 ─► V4
         └─► WP12 ──► WP7 ─┴─► WP13b ─► WP13c ──────────┘

WP10 alongside both phases
```

## 14. Open

* The `dev` value of the `system` records (source `system`, no
  reactor) in the database; the datalogger numbers them with a counter
  of their own, like a device's.
* **Correcting tentative wall times.** The datalogger stamps the times
  and marks them tentative while the clock isn't trusted (5.1); the
  reactor has no clock trust. Who later corrects a tentative stretch's
  wall times once the clock is confirmed (design.md §8.4's
  `clock_confirmed` and `clock_unresolved` records and the `segments`
  table), and how the gap is measured, is open. Suggestion: the
  datalogger, from the supervisor's `system/time` keys and its own
  monotonic stamps; experiment time is never corrected. WP13b.
* The exact `MAX_VALUE_BYTES` (2 KiB proposed), `MAX_KEY_BYTES`
  (128 B), `MAX_META_TEXT` (512 B), `MAX_EVENT_TEXT` (1 KiB) and
  `CHECKPOINT_DELAY` (about 1 s); WP13b, after
  the size test measures the encodings.
* **HAL `devices` and `scan` (and the supervisor's `rescan`) have no
  bound**: one `ReactorInfo` (about 1 KB, up to about 3.5 KB) per device
  the HAL knows, present or not, so two can exceed 4 KiB. Suggestion:
  `devices` answers in pages (`devices(after: Option<DeviceId>)` filled
  device by device below `MAX_MESSAGE`, with a flag for more); the cq
  adapter loops over the pages, so the `Controller` trait and the
  manager's tarpc API keep returning the whole list; `scan` answers the
  slots and the time only, and its adapter reads the devices with
  `devices` afterwards (not atomic with the scan; only for display).
  Alternative: `devices` returns a short summary per device (id, slot,
  state) and the detail comes from `info`, still paged. Needs the
  user's choice (hal.md changes); WP3.
* The exact keys of the system state (`hal/…`, `system/…`,
  `datalogger/…`); WP13a.
* A reactor's readable name (`set_name`) is the manager's, per
  experiment; the supervisor knows no experiment, so `system/reactor/…`
  holds no name. Suggestion: the manager exports the names as keys of
  its own (e.g. `manager/name/<device>`) in its live state. WP13c.
* The exact keys of `run/…` and `status/…` (how the status splits into
  parts, timer ids); WP13b.
* The `RLIMIT_RTTIME` budget and hard limit (e.g. 20 ms and 1 s; to be
  measured, WP14), and the non-RT children's health timeout (60 s to
  start).
* The `history` page size (5000 points until V3 measures it).
* One multi-call binary for the stack, if flash or RSS is tight (WP11
  measures; the user decides).
* Who runs the periodic durability checkpoint of the WAL (design.md §5.5,
  today the supervisor's), now that the supervisor links no SQLite.

## 15. Decisions

The user's choices (all 2026-12-15):
* No separate watchdog process; no new gate condition.
* The manager is its own process, `chibio-manager`; no `chibioctl
  --direct`; an offline mode through `chibio-manager --offline`.
* The supervisor's system state goes through the datalogger, memory only;
  nobody polls the supervisor.
* MessagePack with named fields.
* Phase A (transport, datastore, subscription) first, measured, then
  phase B.
* The per-lease sequence number in the HAL; switch-offs never refused;
  the manager forwards with `seq` 0.
* A one-day device benchmark (V0).
* The collector proposal is the datalogger's specification; this
  document wins where they differ.
* A subscription is one `listen` command, then a one-way stream; a slow
  web may show stale data.
* Messages capped at 4 KiB (`MAX_MESSAGE`), header included, no
  fragments; every message type below it by construction (4.2).
* No thread is created to answer a command.
* The request deadline stays.
* Scripts never travel over the command queue nor go into the database:
  copied into the experiment folder, named by path and hash.
* A hash mismatch fails a join hard (first start and resume); documentation
  and the export never fail; the export carries the `scripts/` folder.
* `sysconfig` system-wide only, `experiment_config` per experiment.
* Script parsing in its own crate `chibio-script`; `scripts()` parses on
  every call, no persistent cache.
* One job per process: the datalogger only the data stream, the manager
  the lifecycle and all other database work, the supervisor only
  processes.
* The manager joins and resumes the reactors directly; the supervisor
  sends one-way presence notices, retried and coalesced; the manager
  pings at its start.
* The reactor states `idle`, `loaded`, `running`, with `join`, chunked
  `resume`, `run`, `stop`, each with experiment and generation.
* The resume state is the device's rows of the `state` table, read
  after a `flush`.
* Accepted: a crashed reactor stays idle until the manager rejoins it; a
  badly broken manager resumes nothing.
* Half-created and half-ended experiments are shown with a clean-up
  action, never repaired automatically.
* Accepted: a supervisor death power-cycles the reactors; no adoption;
  children die with the supervisor through a pipe.
* The datalogger commits as much as it can on stop.
* The datalogger runs no queries; `query` is an expert interface with no
  safeguards.
* The reactor links no SQLite.
* The web stays its own systemd unit.
* Script threads may run RT under `RLIMIT_RTTIME`, with a hard limit as
  backstop on the single CPU.
* Values are small (`MAX_VALUE_BYTES`), refused where set; chunks split
  between values.
* The phase B method tables in rpc-methods.md, with the decisions listed
  there.
* The reactor has no `variables` or `script_state` call; the manager
  answers from the datalogger stream, with `state(device, prefix)`.
* A full state goes as slices. `MAX_MESSAGE` is 4 KiB: one page per
  message, no large kernel allocations, small fixed buffers; nothing
  needs more with keyed state, slices, checkpoints and resume as entry
  slices. `MAX_VALUE_BYTES` drops to about 2 KiB, keys and metadata
  texts are capped where declared.
* The stored state is built by the datalogger from the `value` messages
  and the reactor's checkpoints, written at each commit.
  `flush` doesn't wait for checkpoints; the manager resumes from the stored
  state.
* Three one-way methods to the datalogger: `event` (formerly `append`),
  `value` (formerly `publish`; the supervisor's `publish_system` too, no
  device, no checkpoints) and `checkpoint`.
* No `commit` method: a checkpoint is an offer to commit; `commit: true`
  (at `run`, `stop`, the wedge restart and shutdown) makes it a command
  to commit now. One-way: the reactor never waits for the datalogger.
  Durability is asked for with the manager's `flush` (resume, leave,
  end). The run configuration travels as `run/config/<script>` keys.
* **All reactor state is keyed** (the wire, the datalogger, the database,
  the manager): one kind of entry, a key (`var/`, `script/`, `run/`,
  `status/`), a value or none, optional metadata; no value a growing
  list; values any plain data, passed through unchanged, checked only by
  consumers that need scalars. Writes from outside only to the keys
  writable today. A `state` table replaces the checkpoint blob; history
  stays for `record` variables. Checkpoints within `CHECKPOINT_DELAY`, also
  while idle; the datalogger holds every device's state in memory and
  relays updates and checkpoints; the manager exposes only consistent states
  (`state(device, prefix)`, `watch_next` with a prefix filter;
  `variables` and `script_state` dropped). Resume chunks are plain slices
  of entries.
* `set_value` (formerly `set_variable`) sets any key for debugging,
  except actuator variables (only `manual_set`) and `status/`.
* The reactor has no `status` call; its status is published as
  `status/…` keys. `lifecycle_state` stays a direct call (the phase, not
  a value; not streamed).
* `validate_config` is the manager's, with `chibio-script`; the reactor
  has no such call.
* The reactor's `measure` is called `manual_measure`: an on-demand
  measurement by the user, grouped with the manual calls.
* **No sample records on the wire.** A reactor streams only keyed state
  entries, checkpoints and event records: one continuous stream of key and
  value pairs. History comes from the checkpoints: at each checkpoint the
  datalogger writes a history row
  for every `record` variable changed since the previous checkpoint, and
  every `record` variable at the first checkpoint after a new connection
  and of a segment; readers fill forward. The reactor's sample building
  goes. There is no `MAX_RECORDED`.
* `record` concerns only the history: every key is streamed,
  checkpointed and shown live; the flag, in the key's metadata, tells
  the datalogger which `var/` keys get history rows.
* Event records are made by the runtime, texts cut to `MAX_EVENT_TEXT`;
  batches split between events.
* Health is trimmed and keyed state in the stream, like all other
  state: `hal/…` (published by the supervisor from its liveness poll),
  `system/…`, `datalogger/…`; only changes travel; the manager answers
  from its stream. No on-demand `health` for clients; static
  configuration comes once from `hal_info`. Liveness stays separate:
  the HAL's `health`, a reactor's `ping`, the datalogger's minimal
  `health`.
* Scripts have no `record(map)`; history is the `record: true`
  variables only. Legacy's control is replicated, not its CSV layout.
* History has one row per checkpoint: a `record` variable that changes twice
  within one checkpoint interval keeps only its last value. Accepted.
* The senders number and stamp nothing, and a checkpoint is
  `checkpoint(commit: bool)` only: the datalogger numbers events and
  history rows per device (continued from the database after its
  restart) and stamps every item with its wall and monotonic time on
  reading; order comes from the connection, the device from the hello;
  no duplicate or gap detection, the reactor reports dropped events with
  `records_lost`; experiment, generation, segment, slot and time base
  are `run/` keys. Accepted: timestamps late by the socket wait.
* Scripts get `now()` only, experiment time on the monotonic clock;
  `wall_now()`, `clock_confirmed()` and `info.dt_reliable` go. The
  reactor has no wall clock and no clock trust; after a reboot the
  manager gives the experiment time to continue from (the downtime 0
  with an untrusted clock).
