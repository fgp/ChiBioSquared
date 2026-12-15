# Proposal: a command queue between the stack's processes

Status: **signed off by the user on 2026-12-15** (decisions in section 12),
after an independent review (section 13). Implementation follows
section 11. It works out the user's draft (`docs/rpc-redesign.txt`)
and gives an implementation plan. It isn't implemented. It changes shared contracts (`chibio-api`, `chibio-rpc`,
design.md §2, §3, §7, §9, hal.md), so it needs the user's sign-off before
any work starts.

Related:
* `docs/proposal-data-collector.md` on the local branch
  `claude/stream-to-db-design-7a97b1` (the "collector"; below:
  **collector proposal**). The datastore of this proposal is that
  collector. Its decisions (made by the user on 2026-12-15) carry over
  unless section 7 says otherwise.
* `docs/measurements/process-priorities.md` §8 on `proposal-realtime-threads`
  (below: **priorities report**). Its option 2, a synchronous control path
  without tokio, is what section 5 does for every link inside the stack.

## 1. Summary

* **Inside the stack** (HAL, reactors, datastore, supervisor) the processes
  talk through a **command queue**: Unix sockets of type
  `SOCK_SEQPACKET`, one binary message per request, reply or one-way
  message, with a fixed header and a MessagePack body. There is no tokio, no
  JSON, no blocking pool and no tarpc on these paths.
* **Each serving process has one dispatcher thread.** It reads requests from
  all its connections, checks their deadlines and dispatches each one: it
  answers it at once, queues it on the existing thread that will answer
  it (in the HAL: an executor, `hal-maint`), or queues it on a fixed lane
  thread for slow work (reactor, supervisor, datastore). No thread is ever
  created to answer a command. Any thread can send the reply when it is
  ready. Nothing ever blocks in the dispatcher.
* **Sends never block.** A full socket buffer (`EAGAIN`) is an error. On a
  request it means "the receiver is stuck or overloaded", and the caller
  gets `Unavailable`. On a reply or a stream item the server closes the
  connection. The buffers are sized so that this never happens in normal
  operation.
* **Callers use one connection per thread.** It is made lazily and is local
  to the thread, so threads need no lock and no receiver thread. A call is
  `send`, then `poll` and `recv` on the caller's own thread until the
  deadline. The reactor's script threads get their own HAL connection
  without any code noticing.
* **A new process, the datastore** (`chibio-datastore`, the collector of
  the collector proposal), receives the reactors' records and state as
  one-way messages, commits them to SQLite and serves a live
  **subscription**: a client sends one `listen` command, and from then on
  only receives everything new, until it closes the connection. A
  subscriber that can't keep up is disconnected and catches up from the
  database.
* **Outside the stack** (`chibio-web`, `chibioctl`, tools) everything goes
  through the **RPC service**, a process of its own (`chibio-rpc`, as
  the draft names it). It serves today's
  tarpc + JSON services and forwards each call over the command queue. It
  doesn't relay data. It tells clients where the databases, the scripts and
  the datastore's subscription socket are.
* **The web** reads history from the database itself, read-only, and
  subscribes to the datastore for live data with one thread per web
  process. That thread starts with the first browser and stops after the
  last. The web no longer polls the reactors.
* **One declaration per service.** The `chibio-api` traits stay the
  interface. One macro in `chibio-cq` generates the wire layer from a
  single method list: command ids, classes, deadline groups, codecs and
  the tarpc service. Thin hand-written adapters implement the traits on
  top, for the cq client, the tarpc client and the RPC service.
* **Order of work:** first the transport, the datastore and the web's
  subscription, which removes the polling, the measured cost. The reactors
  keep serving tarpc then. Second, the HAL, reactors and supervisor move to
  the command queue, and the RPC service arrives (section 11).

## 2. Today, in short

design.md §3. tarpc 0.38 with a JSON codec over Unix sockets. Each
process has a 2-worker tokio runtime and runs every handler on tokio's
blocking pool. Switch-off operations get a thread of their own. Blocking
facades put each call on the runtime, or on a helper runtime when called
from inside tokio.

All threads of a process share one connection per server.

A `set_outputs` from a reactor crosses three to four threads on each side:

```
adapters → reactor tokio worker → HAL tokio worker → blocking pool
         → hal-exec-Mx → back the same way
```

The device measured (looseends.md, "RPC cost on the device"):

| Call | Round trip on the device |
|---|---|
| empty call | 1.6 ms |
| `status` | 3.8 ms |
| 4 callers on one connection | about 790 calls/s |

RPC threads take about half of the stack's CPU (priorities report §8.2).
Most of that comes from the web's per-second polls of `status`,
`variables` and `variable_updates` on every reactor.

## 3. Measurements for this proposal (host)

All of these run on the development host, an x86 desktop with several
cores. The empty tarpc call took 43 µs there and 1.6 ms on the device
(37×). That factor comes from a call heavy in thread hand-offs, on several
cores against one, so it **doesn't carry over** to codec CPU or to a socket
round trip. There is no device number for the command queue yet; step V0
(section 11) measures it before the user signs off.

**Transport.** A blocking round trip of a 64-byte request and a 32-byte
reply over a connected `SOCK_SEQPACKET` pair takes **9.4 µs median and
11.3 µs p99**. The server is a `poll`/`recv`/`send` loop. The same empty
call over tarpc/JSON took 43 µs (looseends.md). The difference is the
thread hand-offs: the socket round trip itself costs two context switches.

**Codecs** on real `chibio-api` types:

| Message | JSON | MessagePack (named fields) | CBOR | postcard / bitcode / MessagePack as arrays |
|---|---|---|---|---|
| `set_outputs` args (3 levels) | 145 B, enc 0.40 µs, dec 0.62 µs | 129 B, 0.46 / 0.40 µs | 112 B, 0.45 / 0.99 µs | postcard 59 B, 0.29 / 0.20 µs |
| `VarSnapshot`, 60 variables | 17.4 KB, 26 / 150 µs | 14.0 KB, 22 / 124 µs | 13.0 KB, 21 / 165 µs | **fail** |
| 23 sample records × 9 values | 9.9 KB, 15 / 188 µs | 7.7 KB, 12 / 168 µs | 7.7 KB, 10 / 200 µs | **fail** |
| 1000 records | 443 KB, 0.65 / 8.0 ms | 335 KB, 0.50 / 7.2 ms | 336 KB, 0.42 / 9.0 ms | **fail** |

Three conclusions:

1. **Positional formats can't encode today's types.** This applies to
   postcard, bincode, bitcode and MessagePack in its compact array form.
   The types use internally tagged enums (`#[serde(tag = "kind")]`, about
   20 of them), `#[serde(flatten)]` (`Record`, one in `control.rs`), an
   untagged `Value`, `serde_json::Value` fields and `skip_serializing_if`.
   Those attributes need a self-describing format. They also define the
   JSON forms of the HTTP API, so they can't simply be removed.
2. **The codec isn't the cost.** On the hot path, encoding and decoding a
   control message takes about 2 µs on the host in any format. Even
   scaled by the hand-off-heavy 37×, that is a few percent of today's
   1.6 ms round trip; the rest is hand-offs. For bulk data, decoding dominates and the
   format changes it by 10–20 %. Not sending the data at all saves 100 %:
   deltas instead of snapshots, and the web reading the database directly.
3. **JSON loses float precision today.** In a test of 100 000 floats,
   12 % came back different in the last bit, because serde_json's
   `float_roundtrip` feature is off. MessagePack carries floats as 8 raw
   bytes and is exact.

**Socket limits.** With the default send buffer (212 992 B on the host;
probably 163 840 B on the device's 32-bit kernel, to be checked in V0):
* 26 messages of 4 KiB were queued before `EAGAIN`. A send never wrote
  part of a message.
* A 300 KB message failed at once with `EMSGSIZE`.
* The `net.unix.max_dgram_qlen` limit (10 messages) didn't apply to a
  connected pair, since 26 were queued.
* **Large messages.** The kernel puts at most about 64 KiB of a unix
  datagram into page fragments (`MAX_SKB_FRAGS` pages); the rest must be
  one contiguous allocation. Messages are therefore capped at 64 KiB
  (5.1).

## 4. Processes and links

```
  outside the stack
  ─────────────────
  browser ── HTTP ──► chibio-web ──── tarpc/JSON ────► chibio-rpc ◄── tarpc/JSON ── chibioctl
                       │      │                          │ (RPC service)
     read-only SQLite ◄┘      │ live subscription (cq)   │ forwards every call (cq)
                              │                          ▼
  ────────────────────────────┼──── command queue (cq) ───────────────────────────────
  inside the stack            │
                              │      chibio-supervisor ◄──────► chibio-hal
                              │          │   ▲                     ▲
                              │          │   └── time_status ──┐   │ hardware ops
                              ▼          ▼                     │   │
                       chibio-datastore ◄── records, state ── chibio-reactor ×N
                              │             (one-way)
                              ▼
                       experiment.sqlite
```

| Caller | Callee | Over | For |
|---|---|---|---|
| reactor | HAL | cq | the `Reactor` operations of its device; `health`; `wait_events` |
| reactor | supervisor | cq | `time_status` every 2 s |
| reactor | datastore | cq | `append`, `publish` (one-way); `open`, `commit` (request) |
| supervisor | HAL | cq | `health`, `scan`, `devices`, `force_release`, `reset_*` |
| supervisor | reactors | cq | `ping`, `status`, `join_experiment`, `leave_experiment` |
| supervisor | datastore | cq | `health`; `open_experiment`, `close_experiment`, `wal_truncate` |
| RPC service | all four | cq | forwarding the calls of outside clients |
| web | RPC service | tarpc/JSON | commands, supervisor calls, `sysconfig`, `experiment_config` |
| web | datastore | cq subscription | live records and state |
| web | databases | SQLite, read-only | history, records |
| chibioctl | RPC service | tarpc/JSON | all commands |

**The watchdog.** The draft says "the watchdog also communicates with the
HAL". Today there is no watchdog process. The watchdog is the
`hal-watchdog` thread inside the HAL. It toggles the pin only while its
gate holds: no stuck executor, no bus fault, no controlled power cycle
(hal.md, "Watchdog"). This proposal keeps that unchanged. It doesn't add
the dispatcher to the gate: that would be a new way to cut power to every
reactor, and isn't needed for safety. With a dead dispatcher the leases and
TTLs expire, and `hal-safety` switches the outputs off. A separate watchdog
process is open question Q1 (section 12).

**Two listeners in each serving process.** Each process listens twice:
* `<name>.sock` for the stack's own processes;
* `<name>.ext.sock` for the RPC service, served by a second dispatcher.

The stack's dispatcher can then run at the stack's priority, including
real time if the priorities report's §6 goes ahead. Outside requests are
handled at normal priority and never in front of a reactor's.

## 5. The command queue

### 5.1 Sockets, not shared memory

Choice: **A**, Unix sockets, as `SOCK_SEQPACKET`.

`SOCK_SEQPACKET` over `SOCK_STREAM`:
* **Whole messages.** Each `send` is one message and each `recv` returns
  exactly one. A non-blocking send either queues the whole message or
  fails with `EAGAIN`; it never writes part of one. That is what makes
  "`EAGAIN` is an error" simple. With a stream socket, a partial write
  would leave the connection mid-message: the sender would need a
  reassembly buffer, or would have to close the connection anyway.
* **Concurrent sends.** Several threads may send on one connection: each
  message is still delivered whole. Executor threads use this to send
  replies directly.
* **Peer death.** The peer's death is seen at once (EOF, `POLLHUP`).
  `SO_PEERCRED` gives the peer's pid for logs and for adoption (the
  supervisor's adoption uses it today).
* **Fits the existing code.** Same file permissions (directory 0700,
  socket 0600), the same stale-socket handling (`chibio_rpc::sock::bind`),
  and `epoll` and `poll` like any fd.

The length prefix of the draft stays in the header (5.2). With SEQPACKET it
is a check, not the framing: a message whose prefix doesn't match the
received length is a protocol error, and the connection is closed.

**Shared memory (B) is not recommended:**
* **The gain is small.** It saves the two socket syscalls and a copy, a
  few µs on the host. Against a round trip that is 10 µs on the host, and
  next to a 0.5–1 ms I2C transfer on the device, that is noise.
* **It gives up the process boundary.** A reactor that crashes or wedges
  while it holds the mailbox's lock, or that writes garbage into it,
  affects the HAL. Making this safe needs robust futexes, validation of
  every slot, and recovery of a mailbox whose owner died.
* **Peer death is invisible.** There is no EOF, so each side needs
  heartbeats or pidfds to see that the other died.
* **Lifecycle and wake-ups.** Shared segments must be created, sized,
  found after a restart and cleaned up. Waking needs a futex or semaphore
  per mailbox, with no `epoll` integration.
* **Outsiders can't use it.** The web's subscription would still need
  sockets.

The priorities report rejected shared memory for the same reasons (§8.3
option 3).

**Messages and buffers.**

* **Size.** `MAX_MESSAGE` = 64 KiB, header included. That is what the
  kernel can carry in a unix datagram without one large contiguous
  allocation (section 3). It is plenty for the queue's traffic:

  | Message | Size |
  |---|---|
  | a control call | about 100 B |
  | `VarSnapshot` of 60 variables | 14 KB |
  | a minute of one reactor's records | about 8 KB |
  | `library` (paths of the scripts) | about 50 B per script |
  | `script_info` (one script's declarations) | a few KB |

  There is no fragmentation. A larger message is refused with `TooLarge`:
  by the sender for a request, by the server (an error reply instead) for
  a reply.

  `experiment_state` is committed data, so it moves out of the queue in
  phase B: the RPC service answers it itself, reading the database with
  `chibio-store-read`, as the supervisor does today and as the web reads
  history. It no longer carries script sources (decision of 2026-12-15,
  section 12): only each script's path and hash in the experiment's copy.

  Scripts never travel over the queue (user, 2026-12-15, section 12): the
  library is transferred as paths (7.1), a `join` names scripts by path in
  the experiment's copy of the library, and the run configuration in
  `commit` and `open` carries names, paths and hashes. So no message grows
  towards the limit with the user's scripts.
* **Buffers, per link** (`SO_SNDBUF`, with `SO_SNDBUFFORCE` as root, set
  on both the connecting and the accepted socket):

  | Link | Size |
  |---|---|
  | call connections (one call at a time) | 256 KiB: a few maximum-size messages |
  | multiplexed connections, one-way streams to the datastore, subscriptions | 1 MiB |

  On a host without root (tests) `SO_SNDBUF` is capped by `wmem_max`, 4 MiB
  on the development host.
* **Socket hygiene.**
  - Every socket is `SOCK_CLOEXEC`, because the supervisor spawns children.
  - Every send uses `MSG_NOSIGNAL`.
  - `EPIPE`, `ENOTCONN` and `ECONNREFUSED` mean the peer is gone.
  - `ENOBUFS` and `ENOMEM` (no kernel memory) mean "not delivered", like
    `EAGAIN`.

### 5.2 Messages

All integers are little-endian.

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

Two fields are added to the draft:
* **The deadline.** Today the request's deadline is what keeps a switch-on
  from running after the caller gave up (design.md §3.2). tarpc sends a
  relative deadline and rebuilds it when the frame is decoded. A request
  that waited in a socket buffer while the HAL stalled therefore arrives
  with a fresh deadline: part (1) of the open issue "A stale 'on' can
  still overtake a newer 'off'". `CLOCK_MONOTONIC` is the same for all
  processes on one machine, so an absolute deadline can't become fresh
  again.

  Each side reads it with its own `clock_gettime(CLOCK_MONOTONIC)` type
  (`MonoTime` and `Instant` can't be built from raw nanoseconds).

  Outside clients are covered too: the web and `chibioctl` put the same
  absolute deadline into their tarpc requests (a field the generated
  tarpc methods carry, 5.6). An RPC service that stalls with a request buffered
  can't make it fresh either.
* **The status byte** of the reply. It separates the server's domain
  answer from a refusal by the queue itself, with no extra envelope in
  the body.

**Hello.** The first message on a connection, sent by the client. It
carries:
* the service name;
* the build version;
* the client's name (`reactor-<id>/adapters`, …, for logs).

The server answers with its own build version and an `instance_id`,
random per process start. On a mismatch the server closes the connection
and logs it.

* **It doesn't hold up the first call.** The client sends the hello and
  its first request back to back. The server checks the hello before it
  dispatches anything else on that connection. A switch-off sent on a new
  connection to a stalled HAL therefore waits in the socket buffer, as it
  does today, instead of failing while the client waits for the hello's
  answer.
* **Why it exists.** All binaries are built from one commit (design.md
  §3.6), so no protocol hash is needed. The hello only turns a deployment
  mistake into a clear error instead of garbled decoding.
* **Restarts.** A changed `instance_id` on reconnect tells the client the
  server restarted. Today `wait_events` does this on its own; with the
  hello every client can.

**Body codec: MessagePack (`rmp-serde`, named fields).**
* It is the only binary candidate that encodes every type unchanged
  (section 3).
* It is a standard format, so a capture can be turned into JSON by any
  MessagePack tool, and `chibioctl` gets a `cq-decode` command.
* It is exact for floats.

Not chosen:
* **postcard** (or bitcode) is faster for small messages, but needs a
  second set of wire types without the serde attributes, for a gain the
  measurements in section 3 don't justify. It can be revisited per
  message if the device measurements (section 11, step V2) show the codec
  matters.
* **rkyv** (zero-copy) would need its own derives on every type.
* **CBOR** is slower to decode than MessagePack.

### 5.3 Client side

**One connection per thread.** A client object (`CqClient<S>`) holds the
socket path and its options. It keeps a connection for each thread that
uses it, made at that thread's first call. The connection lives in a
`std::thread_local!` map keyed by the client's id, so it is closed when
its thread exits.

The `thread_local` crate's `ThreadLocal` doesn't fit: it keeps a value
after its thread ends, and hands it to a later thread with the same id,
possibly with an unread reply.

A call:
1. encodes the request;
2. `send(MSG_DONTWAIT)`;
3. `poll`s its own connection until the deadline (plus 250 ms grace, as
   today);
4. `recv`s; a reply with an older request id (a late reply to a call
   that timed out) is discarded, not an error;
5. decodes.

There is no lock, no receiver thread and no hand-off. A thread has at
most one call outstanding, so a reply never belongs to another caller.
`Arc<dyn Reactor>` stays shareable, so the coordinator, adapters, script
and measure code don't change. The lock-free connection per script thread
that the draft considers comes with it.

| Event | Result for the caller |
|---|---|
| `EAGAIN`, `ENOBUFS` on send | `Unavailable("busy")`, not delivered. The connection stays. On a call connection (one call at a time) this practically can't happen; it matters for the multiplexed and one-way links. A stuck server is seen on call connections, as today, only by the timeout |
| larger than `MAX_MESSAGE` | `TooLarge`, not delivered |
| no reply by deadline + grace | `Timeout`. Outcome unknown. The connection stays, and the late reply is discarded by its id |
| EOF, `ECONNRESET` | `Unavailable`. Outcome unknown; reconnect at the next call |
| reply status 2 | `Timeout` (expired), `Unavailable` (busy, shutting down) or `Internal` (unknown command, protocol error), as today |
| connect fails | `Unavailable` (`Timeout` if the connect time runs out). The connect time is 1 s, but for `safety` calls it is the call's own deadline, so a switch-off from a new thread isn't lost to a slow accept |

There are no retries, as today (design.md §3.5).

**A multiplexed connection** (`CqMux`), for the one client that needs many
calls in flight: the RPC service, on tokio. It is `AsyncFd` around the
socket, and a map from request id to waiter.

**A listener connection** (`CqListen`), for subscriptions. It sends the
`listen` command as a one-way message (kind 2), then only receives stream
items until it is dropped. It is blocking; the web's live thread owns
one.

The supervisor's parallel calls at experiment creation run on scoped
threads today, and each of those simply gets its own connection.

**Connection counts.** Per reactor: about 10 connections to the HAL
(adapters, coordinator, one per script, measure threads), one to the
supervisor and one to the datastore. With 8 reactors that is fewer than
100 connections, which `epoll` handles without effort. The kernel charges
send-buffer memory only for queued data, so idle connections cost almost
nothing.

Threads that call once and end (`api-hal`) reconnect each time: connect
and hello take an estimated 0.2–0.5 ms on the device. They become workers
of the reactor's pool (5.4), which keeps its connections.

### 5.4 Server side

**The dispatcher.** One thread per listener (`cq-dispatch`, and
`cq-dispatch-ext` for the RPC service's listener, section 4). It runs `epoll`
over the listening socket and its connections. Per connection it reads at
most 16 messages per wake-up, round-robin, so one busy client can't starve
the others. It checks the header and the hello, then dispatches by the
method's **class**. The class is declared once with the method (5.6) and
replaces today's `Run`.

**No thread is created to answer a command.** Every request is answered by
a thread that exists for the life of the process: the dispatcher, an
existing HAL thread, or a fixed **lane**. A lane is one long-lived thread
with a FIFO queue, for one kind of slow work.

| Class | The dispatcher | Who replies |
|---|---|---|
| `Inline` | runs the handler itself | the dispatcher |
| `Deferred` | validates, then queues a job with a `Responder` on a thread that already exists | whoever finishes the job: an executor, the event hub, `hal-safety`, `hal-maint` |
| `Lane(name)` | queues the request on that lane | the lane's thread |
| `OneWay` | runs the handler; there is no reply | — |

**Rules for the classes:**

* **`Inline`** handlers take only leaf locks: locks never held across I/O,
  a compile or a script run. They make no cq call and wait for nothing. A
  debug build asserts that an `Inline` handler took less than 5 ms.

  This rules out more than it seems. Reactor `status` and `script_state`
  take `host.inner`, which `Host::start` holds across `compile_all`
  (`runtime/host.rs:380-392`), so they go to a lane until that lock's scope
  is narrowed (a todo, not part of this work). `validate_config` compiles,
  so it goes to a lane too.
* **Lanes are chosen so that a stop never waits behind unrelated slow
  work.** In the reactor, `measure` (up to 60 s) has a lane of its own. The
  stops are on the lifecycle lane: they wait for the lifecycle lock anyway,
  today as here.
* **HAL switch-offs that wait for several jobs** (`all_off`,
  `all_off_everywhere`, `release`'s and `force_release`'s safety pass)
  become `Deferred` with a join counter. The last job to finish runs the
  completion (`complete_pending`, `ops.rs:1021-1045`) and replies. No
  thread waits.
* **Nested calls.** A handler that makes a cq call is on a lane, never
  `Inline`. Example: supervisor `health`, which asks the HAL with a 5 s
  deadline.

**Every method is classified in WP0**, with the locks it takes (file and
line), not only the examples here. A first assignment:

| Process | `Inline` | `Deferred` | Lanes |
|---|---|---|---|
| HAL | `info`, `health`, `devices`, `acquire`, `fault_list`, `sim_snapshot` | on the executors: `set_outputs`, `run_pump`, `pulse`, `renew`, `release`, `stop_pumps`, `read_temperatures`, `measure_spectrum`, `reset_heater_lock`, `all_off`, `all_off_everywhere`, `force_release`, `sim_set_od`; on the event hub: `wait_events`; on `hal-maint`: `scan`, `reset_fault`, `reprobe_slot`, `fault_inject`, `fault_clear` | none |
| reactor | `ping`, `variables`, `manual_keepalive` | — | `api` (short calls): `status`, `script_state`, `set_variable`, `manual_set`, `release_manual`, `validate_config`; `lifecycle`: `join`, `join_experiment`, `leave_experiment`, `activate_script`, `deactivate_script`, `deactivate_all`; `measure`: `measure` |
| supervisor | `time_status`, `list_reactors`, `current_experiment` | — | `api`: `health`, `rescan`, `confirm_time`, names, notes, `list_experiments`, `restart_reactor`, `reset_*`, `library`, `script_info`; `experiment`: `create_experiment`, `end_experiment`, `delete_experiment`, `export_csv` |
| datastore | `health`, `listen` | — | `store`: `open`, `commit`, `open_experiment`, `close_experiment` |

The datastore's `append` and `publish` are `OneWay`.

**Why the HAL needs no lane.** Every HAL operation already has a thread
that does its work:
* device operations run on the slot's executor (`hal-exec-Mx`);
* scans and re-probes are what `hal-maint` already does on its own (the
  auto-scan; a requested scan is coalesced with a running one,
  `scan.rs:100-125`);
* expiries are `hal-safety`'s job.

The dispatcher only queues and records who to answer. A requested scan is
queued for `hal-maint`, which runs it and replies.

**What a lane costs.** Requests on a lane wait for the ones in front of
them, where today each got its own blocking-pool thread. That is intended:
* the reactor's lifecycle calls serialise on the lifecycle lock anyway;
* the supervisor's experiment operations serialise on `exp_op` anyway;
* the reactor's and supervisor's `api` lanes run only short calls.

A `mutate` request that waited on a lane past its deadline is dropped when
its turn comes, like an expired executor job.

**Deadlines.** Every method still declares `mutate`, `always` or `safety`.
* The dispatcher drops an expired `mutate` request before dispatching it,
  and answers `refused: expired`.
* `safety` and `always` requests are never expired.
* A `Deferred` job carries the deadline, and the executor checks it when
  the job starts (`device_op_until`, unchanged): a job whose caller timed
  out is skipped there, as today.
* `safety` jobs go to the front of the executor queue, as today
  (`pass_now`, `submit_all_off`).

The rule of design.md §3.2 therefore stays: a switch-on never runs after
its deadline, and a switch-off is never dropped.

**Closing a connection never drops a request.** On `EPOLLHUP` or EOF the
dispatcher first reads and dispatches everything still queued on the
connection, then closes it. A client that timed out and went away has
still delivered its switch-off. (Its reply is dropped.)

**Order.** The dispatcher handles one connection's requests in the order
they were sent, and queues `Deferred` jobs on the executor in that order.

This narrows the open issue "A stale 'on' can still overtake a newer
'off' inside the HAL RPC server", but doesn't close it:
* **Fixed:** the absolute deadline removes the "fresh deadline" part, and
  per-connection order removes reordering inside the server for calls
  that share a connection.
* **Covered:** the adapters' calls, because the adapters serialise them
  through the `StepLock` (`adapters/steplock.rs`). Each call is answered
  before the next is made.
* **Not fixed:** calls on different connections, for example:
  - two unserialised threads;
  - the RPC service's ordinary and urgent lanes (a `manual_set` on, then a
    `release_manual` on the urgent lane);
  - a stall shorter than the 30 s deadline.

The open issue's own fix, a per-lease sequence number in the output
requests, closes the rest for the HAL. It is part of WP3 (decision Q6,
12.1).

**Replies from other threads.** `Responder` holds an `Arc<Conn>` that owns
the fd (`OwnedFd`) and the request id; raw fd numbers are never kept, so a
reused number can't receive someone else's reply.
* `respond(result)` encodes and sends with `MSG_DONTWAIT | MSG_NOSIGNAL`.
* On `EAGAIN` it shuts the connection down. The client sees EOF, its
  outstanding calls fail as "outcome unknown", and it reconnects.
* A `Responder` dropped without an answer sends `Unavailable` (today's
  `OneShot` semantics).
* A reply to a connection that has closed is dropped.
* After a `shutdown()` the dispatcher removes the fd from `epoll` at once,
  so a level-triggered `HUP` can't spin the loop. The fd itself closes
  when the last `Responder` is gone: one queued behind a stuck executor
  keeps it open until then.

**Stuck detection.** The dispatchers are not in the watchdog's gate
(section 4). The supervisor's `health` and `ping` calls (both `Inline`)
time out when a dispatcher hangs, and the supervisor restarts that
process, as for any hung child today.

**Priority.** The stack's dispatcher (`cq-dispatch`) runs at the priority
of the threads it serves: in the HAL, at the executors' priority, real time
if the priorities report's §6 goes ahead. The RPC service's dispatcher
(`cq-dispatch-ext`) and the workers run at normal priority.

**Start-up and shutdown** stay as they are: bind only once ready (the HAL
after `HalCore::start`). On SIGTERM: stop accepting, `shutdown()` every
connection, then the process's own shutdown (HAL: all-off, watchdog low).
Replies from lanes and `Deferred` jobs after that are dropped.

### 5.5 What the HAL core needs

`HalCore` today answers each operation on the calling thread: it queues a
job and waits for its `OneShot`. The dispatcher must not wait, so the hot
operations get a completion form:

```rust
fn set_outputs_then(&self, dev, lease, levels, ttl, deadline: Option<MonoTime>,
                    done: impl FnOnce(HalResult<()>) + Send + 'static);
```

`device_op_until` already builds a job and a reply, and its `f` is already
`Fn + Sync` in an `Arc` (`hal-core/src/lib.rs:311-371`). The completion
form passes `done` as the reply. The details:

* **A device that moved.** Today the waiting thread re-routes up to three
  times. In the completion form the job itself re-submits to the new
  slot's executor, with the remaining count.
* **The synchronous wrappers** become "call `_then`, wait for `done`".
  They keep waiting through the `Clock` with the deadline
  (`wait_take_until`), so the virtual-clock tests (design.md, invariant 14)
  and the in-process users (tests, `chibioctl script test`,
  `chibio-hal-diag`) don't change.
* **`wait_events`** registers its `Responder` with the `EventHub` instead
  of parking a thread. `notify` answers every registered waiter whose
  `after_seq` is now covered. Expiry runs on `hal-safety`, which already
  waits on the `Clock`. One implementation then serves the in-process and
  the cq path, in virtual and real time.
* **The deadline** becomes an explicit argument on these paths. It
  replaces the thread-local request deadline
  (`chibio_clock::request_deadline`), which `device_op` reads today.
* **Scans** (`scan`, `reset_fault`, `reprobe_slot`) are queued for
  `hal-maint`, which runs them as it runs the auto-scan and calls `done`.
* **Every HAL operation** is `Inline` or `Deferred`; the HAL has no lane
  and no worker (5.4).

### 5.6 One declaration, two transports

Today the services are listed three times by hand: in `service.rs` (tarpc
traits), `client.rs` (deadline groups) and `server.rs` (run classes). They
become one table per service, given to a `macro_rules!` macro in
`chibio-cq`:

```rust
chibio_service! {
    service Hal: HalTraits, socket "hal.sock", errors HalError;
    1  info(device: DeviceId) -> ReactorInfo                 [Inline,   read,   DEFAULT];
    10 set_outputs(device: DeviceId, lease: LeaseId,
                   levels: Vec<OutputLevel>, ttl: Option<Duration>) -> ()
                                                             [Deferred, switch(levels), DEFAULT];
    …
}
```

* `switch(levels)` makes a call that turns something off `safety`
  (today's rule `set_outputs` with all levels 0).
* The command numbers are explicit, and the macro checks they are unique.

**The macro generates the wire layer only:**
* the command ids, classes, `mutate`/`always`/`safety` and deadline
  groups;
* a request and reply type per method, and their codecs;
* the cq dispatch table, which calls a generated `HalServerOps` trait
  with one flat method per table row;
* the tarpc service, with the absolute deadline as an extra argument
  (5.2), and its async client.

**The adapters stay hand-written.** They are short and change rarely:
* `cq::HalClient`: implements the `chibio-api` traits (`Controller`,
  `Reactor` through `.device(id)`, `HalAdmin`) over the generated calls.
* `HalServerOps` for `HalCore`: maps the flat methods onto the trait
  methods and the completion forms.
* The RPC service's forwarding: one generic function per service, from tarpc
  request to cq request.

Mapping flat methods with owned arguments onto `Controller`/`Reactor`/
`HalAdmin`, with their `&str` and slice arguments, would make the macro
large and hard to read, for little gain.

So every component is still written against the `chibio-api` traits: the
in-process `HalCore`, the cq client, the tarpc client and the fakes in
tests are interchangeable, as design.md §2.2 says today. A new method is
added in its table and in the trait; the compiler then points at each
adapter that needs it.

**Crates.**

| Crate | Content | Used by |
|---|---|---|
| `chibio-cq` | lib: the transport (5.1–5.4), the macro, the service tables and the wire types, the cq clients and servers; no tokio, no tarpc | every process |
| `chibio-rpc` | lib: the tarpc services and their async clients, generated from the same tables; bin `chibio-rpc`: the RPC service | the web, `chibioctl`, the RPC service |

Each table is a `macro_rules!` list that both crates expand: `chibio-cq`
into the cq side, `chibio-rpc` into the tarpc side. So the list exists
once, and the control processes don't link tarpc or tokio.

**Values JSON can't carry.** MessagePack can carry NaN and infinity; JSON
can't. The round-trip tests cover what crosses both transports, and the
RPC service refuses a non-finite float it can't send on, with a clear error.

## 6. The datastore

`chibio-datastore` is the collector of the collector proposal, sections
3.1–3.5, with the command queue as transport. That covers:
* records sent without acknowledgement;
* gaps in `seq`, marked with `records_lost`;
* state published as "latest value wins";
* one commit per interval for all devices;
* the supervisor writing its own rows directly.

The protocol of its §3.2 and §3.4 maps onto the queue as follows:

| Call | Class | Kind |
|---|---|---|
| `append(device, folder, records, checkpoint?)` | `OneWay` | one-way; on `EAGAIN` the reactor keeps the batch and retries for a few seconds, then drops it (a gap) |
| `publish(device, state_delta)` | `OneWay` | one-way; latest value wins in the sender, so `EAGAIN` just merges into the next send |
| `open(device, folder) -> Loaded` | lane `store` | request |
| `commit(device, folder, records, checkpoint, run_config?)` | lane `store` | request: the forced points; `run_config` (only at the join) is names, paths and hashes, never script text |
| `listen(ListenRequest)`, then stream items until the client closes | `Inline` | subscription (6.1) |
| `health`, `open_experiment`, `close_experiment` | `Inline` / lane `store` | from the supervisor |

The datastore runs no queries (collector proposal §3.1). Its threads are:
* the dispatcher;
* the lane `store`, for `open` and `commit`;
* the committer, which commits every `commit_interval`, 60 s by default.

The committer copies what it commits out of the board under the board's
lock. It never holds that lock while it writes or syncs, so `append`,
`listen` and the stream are never delayed by the flash.

### 6.1 The board and its subscriptions

The draft's "board" is the datastore's memory:
* per device, the uncommitted records;
* a **window** of committed records, kept for at least two commit
  intervals;
* the newest state (variables, status, script states).

**A subscription is one command, then a one-way stream.** The client
connects and sends a single command:

```
listen {devices: all | [..], after: {device: seq}, state: bool}
```

After that it sends nothing more. The datastore sends **stream items** on
the connection until the client closes it, or until the datastore closes
it because the client is too slow. A subscription has no reply and no
request id.

**The items, in order:**

1. **`start`**, first and once:
   - the datastore's `incarnation`;
   - per device: `first_seq_held`, `last_seq`, `committed_seq`, connected
     or stale;
   - per device, `covered`: whether the board still holds everything
     above `after`.
2. **The state snapshot**, if `state` was asked for.
3. **The backlog:** the records the board holds above `after`, per device
   in `seq` order.
4. **Live items**, from then on:

| Item | Content |
|---|---|
| `records` | device, a batch of records in `seq` order |
| `state` | device, a state delta and its version (collector proposal §3.4) |
| `committed` | device, `committed_seq`: everything up to it is in the database. Lets the web drop its copy of uncommitted records |
| `connection` | device, connected or stale (its reactor's link dropped or came back) |
| `gone` | device: no longer in the supervisor's list (Q3) |

**Rules:**

* **Too slow.** On `EAGAIN` the datastore closes the connection, as the
  draft says. The client reconnects and sends `listen` again with the last
  `seq` it received per device.
* **A slow web is acceptable.** Normally the web has plenty of CPU to
  keep up. When it doesn't, its view is a little stale until it catches
  up. The datastore never slows down, buffers more or waits for a
  subscriber. The client waits 1 s before it reconnects, so a web that
  stays overloaded costs the datastore at most one backlog per second.
* **No livelock at the start.** A burst of backlog that overflows the
  buffer closes the connection too. But the client has received and kept
  part of it, so its next `listen` starts later. Each attempt makes
  progress, as long as the client takes anything at all.

  The backlog is small anyway: at most the window, two commit intervals
  of records. With 8 reactors at about 25 records per minute that is
  about 400 records, 140 KB of MessagePack, against a 1 MiB buffer.
* **The window moved past it.** If `covered` is false for a device, the
  client first reads that device's records from the database up to
  `committed_seq`, then uses the backlog above it. Those records are
  committed, because the window holds more than two commits.
* **A new incarnation** (the datastore restarted) means: reload from the
  database. The uncommitted records of the old incarnation are lost and
  marked as a gap.
* **Item size.** The datastore splits a batch of records into items below
  `MAX_MESSAGE`. A live batch is a single handler run's records, well below
  it. A state snapshot of 60 variables is 14 KB.
* **One-off reads use the same command.** Examples: `chibioctl history`,
  the web's first page load, `GET /reactors/{id}` without an open stream.
  The client sends `listen`, reads up to the end of the backlog (the
  `last_seq` of `start`), and closes. There is no second kind of request
  for "what isn't committed yet" or "the current state".

Sending the stream costs the datastore one encode per item. The same bytes
go to every subscriber; with one web process that is one.

### 6.2 What it replaces

These go away:
* in the reactor: the tail, its SQLite connection and the history, records
  and updates calls (collector proposal §4);
* in the supervisor: the history relay;
* in the web: the per-second `status`, `variables` and `variable_updates`
  on every reactor.

## 7. Outside clients: the RPC service and the web

### 7.1 `chibio-rpc`

A small process that serves today's tarpc services, generated (5.6), on its
own tokio runtime:
* `control.json.sock`: the supervisor;
* `hal.json.sock`: the HAL;
* `reactors.json.sock`: every reactor. Each method gets the device as an
  extra argument, so the RPC service needs no socket per reactor, and no
  client needs the reactor list to open one.

Every call is forwarded over a `CqMux` to the `.ext.sock` listener of the
process that serves it (section 4), with the caller's absolute deadline
(5.2). The RPC service learns the reactors' sockets from the supervisor's
`list_reactors`, kept for 1 s as the web does today. It holds no other
state.

It adds two queries, one for the system and one for an experiment. They
are kept apart: nothing per-experiment is in `sysconfig` (user,
2026-12-15).
* `sysconfig() -> {data_root, library_root, library: [{path, name, mtime}],
  datastore_socket}`: the installation. `library` lists the script library
  as paths under `library_root`, the system scripts first.
* `experiment_config(experiment) -> {folder, database, scripts_dir,
  scripts: [{path, sha256}]}`: one experiment, read from its folder and
  database. `scripts` is the copy of the library made when the experiment
  was created (the scripts never go into the database, only their hashes).

Which experiment is current, and the reactors, stay with the supervisor
(`current_experiment`, `list_reactors`): they are state, not
configuration.

**The scripts: paths, as the draft says.** Script sources never cross the
queue or the RPC service (user, 2026-12-15: "never"). Clients get paths
from `sysconfig` and `experiment_config`. A script's declarations (title,
description, standard flag, `needs`, `owns`, its variables) need it
compiled; the set-up page needs them before an experiment exists, to show
which scripts conflict. So the script parsing moves out of `chibio-control`
into a crate of its own, `chibio-script` (WP12): the Rhai engine and the
loader of a script's top level, without the reactor's runtime, adapters or
HAL. Two calls give the declarations (user, 2026-12-15):
* `scripts() -> [{path, name, info}]` (RPC service): the library's
  scripts, each parsed with `chibio-script` on every call. There is no
  persistent cache, because invalidating one is hard; an in-process cache
  that compares each file's modification time is allowed.
* `experiment_scripts(experiment, include_sources) -> [{path, sha256,
  info, source}]` (RPC service): the scripts of an experiment, read from
  its database. With `include_sources`, `source` is the text of the
  experiment's copy, read from its `scripts/` folder and checked against
  the hash (a mismatch adds a warning comment at the top, see below). This
  is a tarpc call to outside
  clients, not a command-queue message, so it has no size limit.

A reactor is joined with `ScriptSpec {name, path}`, a path in the
experiment's copy; until phase B the supervisor's `library` and
`script_info` list the library as before.

The experiment's export (zip) contains the whole `scripts/` folder of the
experiment (user, 2026-12-15).

**A copy whose hash doesn't match, or is missing** (user, 2026-12-15).
The rule: running a script fails hard; handing it out as documentation
never fails. The UI's queries count as documentation, because what they
need from a script (its declarations) was extracted into the database at
creation; the text they show is for reading only. Loading it to run fails
hard: at a join the reactor can't join, and at a
resume (the reactor process restarted) it doesn't run; the copy might be
truncated. The error shows in the reactor's status and log. Queries for
the UI and the export never fail on it:
* every query that hands out a script's text (the export,
  `experiment_scripts` with sources) puts one comment line at the top of
  that text, warning that the hash differs from the one recorded at
  creation; a missing file in the export becomes a file with only such a
  comment. The supervisor
  writes them there when it creates the experiment: it copies the library
  into the experiment's `scripts/` folder, parses each copy and stores its
  path, hash and declarations (or the compile error). The source text is
  never stored in the database.

`info` is a `ScriptInfo` or the compile error. The supervisor's `library`
and `script_info` go; the supervisor and the RPC service link
`chibio-script`, the reactor too (to run the scripts).

Until phase B there is no RPC service: the supervisor's `library` and
`script_info` stay as they are and are removed in WP6/WP7.

* **Datastore calls.** The RPC service doesn't forward reads to the datastore,
  as the draft says. Clients subscribe to it directly (the socket is in
  `sysconfig`) and read the database themselves.
* **Where it runs.** It is started and adopted by the supervisor, like the
  HAL. An RPC service that is down only cuts off the outside: the stack runs
  on.
* **Load limits.** It runs in the web's scheduling class (priorities
  report layer 1: nice, autogroup), so outside load is held back before it
  reaches the stack. Towards the stack it allows at most 30 requests in
  flight per target. A burst of outside calls therefore never fills a cq
  buffer. On the tarpc side, tarpc's limit of 32 in flight per connection
  still applies between the web and the RPC service, so the web keeps its
  guards (`backend.rs`), unchanged.
* **The urgent lane.** Switch-off calls (class `safety`, and the reactor's
  stops) bypass the RPC service's limits. On the cq side they use their own
  connection per target, so they never wait behind a full ordinary
  connection. Ordinary and urgent calls are therefore not ordered against
  each other (5.4, "Order").

### 7.2 The web

* **Commands** (set a variable, manual control, activate, measure, join,
  experiments, time) go to the RPC service as today. The tarpc client is
  generated, and the routes are unchanged.
* **History and records**: read-only from the databases, through
  `chibio-store-read`, the reader rules of design.md §7.11, and the
  collector proposal §3.6:
  - the merge with uncommitted records is a library function;
  - the uncommitted records come from a short `listen` (6.1).
* **The live thread.** It is created when the first SSE client connects,
  and ends 30 s after the last one leaves (so a page reload doesn't restart
  it). It is a plain thread with a `CqListen`:
  - it subscribes to the datastore;
  - it turns the stream into today's SSE events (`reactor`, `vars`,
    `values`, `updates`, `gone`), once for all browsers;
  - it hands them to the tokio broadcast that exists today.

  The per-second poller (`stream.rs`) goes. The supervisor's `health` and
  the reactor list stay a poll through the RPC service, every 2 s, or come
  through the board (Q3).
* **Manual sessions.** The keep-alive every 3 s goes through the RPC service's
  urgent lane, as today.

### 7.3 `chibioctl`

`chibioctl` talks to the RPC service; its commands are unchanged. Two
exceptions:
* `chibioctl history`, `records` and `updates` read the database (with
  `--data-dir`, as `export` does) plus the subscription.
* `chibioctl watch` (new) prints the subscription.

When the RPC service is down, `chibioctl` can't reach the stack (no
`--direct` mode for now, decision Q2). `chibio-hal-client` talks to the
HAL over cq for diagnosis.

### 7.4 Phase B restructure: datalogger, RPC server, small supervisor

Decided with the user on 2026-12-15. Where it differs from 6, 7.1–7.3 or
`docs/rpc-methods.md`, this section wins; those are brought in line when
the package below is implemented.

**One job per process.**

| Process | Job | SQLite |
|---|---|---|
| `chibio-datalogger` (today's datastore, renamed) | the stream of experimental data only: appends, state publishes, commits, the live subscription | writes |
| `chibio-rpc` (the RPC server) | everything else about experiments and the database: create, list, notes, names, end, delete, export, history, records, scripts; the outside clients' only backend | reads and writes |
| `chibio-supervisor` | launches and monitors the processes (HAL, reactors, datalogger, RPC server, web); clock trust | none |
| `chibio-web`, `chibioctl` | UI and command line, only through the RPC server | none |

The supervisor shrinks to what a monitoring process that must not fail
needs: no SQLite, no Rhai, no experiment lifecycle.

**The experiment lifecycle runs in the RPC server.**
* *Create:* the RPC server creates the database, copies the library into
  the experiment's `scripts/`, parses each copy (`chibio-script`) and
  stores path, hash and declarations, sets the current-experiment pointer,
  tells the datalogger to open the experiment, has the reactors join, and
  informs the supervisor, which only learns what it needs to run and watch
  the processes.
* *End:* the RPC server has the reactors leave (their forced commits), tells
  the datalogger to close the experiment, then writes the end.
* *Join* (user, 2026-12-15): the RPC server looks up each script's path
  and hash (from the `scripts` table it wrote at creation) and sends the
  supervisor a join message for the device: the scripts to load and
  activate. The supervisor keeps it in memory and forwards it to the
  reactor, which checks the files against the hashes, gets its checkpoint
  and last `seq` from the datalogger (`open`), and starts its script
  threads. The reactor receives only paths and hashes; the datalogger
  stores the run configuration as it comes and looks nothing up.
* *A reactor dies:* the supervisor restarts it and sends the same join
  again; resume and join are one code path in the reactor.
* *The supervisor dies* (expected only if someone kills it): everything
  restarts. No adoption: the unit runs with systemd's default
  `KillMode=control-group`, so systemd stops every process of the stack
  (the HAL switches all outputs off on SIGTERM) before it starts the new
  supervisor; outside systemd the new supervisor first terminates the
  holders of the stack's lock files. The new supervisor starts the
  processes, then asks the RPC server to continue the current experiment,
  and the RPC server sends the join messages as after a create. The outputs
  are off for those few seconds and the stirrer goes through its spin-up
  again; accepted. The adoption code goes. Because the HAL stops too, the
  watchdog pin stops toggling and the reactors lose power (hal.md, "a
  clean HAL shutdown"): a supervisor death is a power cycle of all
  reactors, followed by boot-wait, scan and re-initialisation. Accepted
  and signed off by the user (2026-12-15, review finding B1): a crash of
  the small supervisor is not expected, the cut lasts seconds, and after
  something that odd a harder reset is welcome. This is the one deliberate
  exception to "no new power cuts".
* *Children die with the supervisor* (user, 2026-12-15), also outside
  systemd: the supervisor creates one pipe at start and keeps its write
  end; every child inherits the read end (and only that; `CLOEXEC` on
  everything else) and watches it in its dispatcher's epoll set or a small
  thread. When the supervisor is gone, for whatever reason, the read end
  reports EOF and the child shuts down as on SIGTERM (the HAL switches all
  outputs off first). Not `PR_SET_PDEATHSIG`: it fires when the *thread*
  that started the child exits, and the supervisor starts children from
  several threads (restarts, the API lane). Under systemd the unit's
  `KillMode=control-group` stop does the same a second time.
* *The datalogger commits as much as it can when it is told to stop*
  (SIGTERM or the pipe's EOF; user, 2026-12-15). All children learn of
  the supervisor's end at the same moment, so the reactors' last appends
  may still be on their way. The datalogger first commits everything it
  holds, with the newest checkpoints; from then on it writes each append
  batch as it arrives, in a transaction of its own (up to 64 records; with
  WAL and `synchronous=NORMAL` a commit costs no fsync). When every
  reactor connection has closed, or after 2 s, it runs a WAL checkpoint
  (which syncs) and exits. The reactors, on their side, flush their send queue before
  they close (no forced commit: the datalogger may already be going).
* *The datalogger restarts:* it reads the current-experiment pointer
  itself; nobody reopens anything.
* *RPC server down:* no experiment can be created or ended and the UI is
  cut off; running experiments go on.

**Two writers on the experiment database:** the datalogger (records,
checkpoints) and the RPC server (metadata: creation, notes, names, end).
SQLite serialises them; the RPC server's writes are short single-row
transactions, so a commit never waits long behind one.

**The calls for clients** (tarpc/JSON, specialised):
`experiments()`, `experiment(folder)`, `experiment_state`,
`experiment_scripts(experiment, include_sources)`, `scripts()`,
`sysconfig()`, `experiment_config`, `records(device, after, limit,
filter)`, `history(device, query)`, `export(...)`, and the writing calls
`create_experiment`, `end_experiment`, `set_notes`, `set_name`,
`delete_experiment`; commands to the HAL and reactors as before.

**Live data: `watch_next(cursor, max_wait) -> {items, cursor}`**, a long
poll, since tarpc has no server-side streams. The RPC server is the
datalogger's one subscriber and keeps a short window of recent items; it
holds no state per client. The cursor (per device a `seq`, plus the
datalogger's incarnation) continues from where `history` or the last
batch ended, so the joining of committed and live data happens in one
place. A new incarnation tells the client to reload. The web keeps its
SSE events to the browser unchanged on top of it.

**The reactor links no SQLite** (user, 2026-12-15). It only ever
receives script paths and hashes; it never opens the database, not even
read-only. How the hashes reach it at join and at resume is in the WP13
entry.

**`query(sql, params) -> {columns, rows}`**, an expert interface, exposed
as `chibioctl db query` (the device's own `sqlite3` is too old to open the
databases). It runs the SQL as given on a normal read-write connection,
with no limits and no safeguards; careful use is up to whoever runs it
(user, 2026-12-15). The web doesn't use it. Its help text and the docs say
so.

## 8. Threads, before and after

| Process | Today | After |
|---|---|---|
| HAL | 2 tokio workers, blocking pool (one thread per request in progress), up to 64 safety threads, executors, hal-safety, hal-maint, hal-watchdog | `cq-dispatch`, `cq-dispatch-ext`, executors, hal-safety, hal-maint, hal-watchdog |
| reactor | 2 tokio workers, helper runtime, blocking pool, `api-hal` per lifecycle call, coordinator, adapters, scripts, measure, script-completions, shutdown | `cq-dispatch`, `cq-dispatch-ext`, lanes `api`, `lifecycle`, `measure`, coordinator, adapters, scripts, measure, script-completions, `ds-send` (records and state to the datastore), shutdown |
| supervisor | 2 tokio workers, helper, blocking pool, sup-* | `cq-dispatch`, `cq-dispatch-ext`, lanes `api`, `experiment`, sup-* |
| datastore | — | `cq-dispatch`, `cq-dispatch-ext`, lane `store`, committer |

Every thread in the stack's four processes exists for the life of the
process (or of its script or measurement, as today); none is created per
request.
| RPC service | — | tokio (2 workers) |
| web | tokio | tokio, live thread |

There is no tokio left in the HAL, the reactors, the supervisor or the
datastore. The reactor keeps `tokio::signal` only for SIGTERM; a
`signal-hook` thread or a `signalfd` in the dispatcher replaces it.

## 9. What this design does worse than today

1. **We own the protocol.** tarpc gave us framing, request ids, deadlines,
   concurrency limits, cancellation and reconnects, tested by others. Now
   it is our code, and every corner needs our own tests:
   - replies after close;
   - `EAGAIN` on each side;
   - hello mismatches;
   - reconnects;
   - fairness;
   - draining before close;
   - fd lifetimes.

   Estimated new code: about 2500 lines for `chibio-cq` (client, blocking
   and async mux, two dispatchers, hello) and 300 for the
   wire-layer macro, plus tests of about the same size. `chibio-rpc` today
   is 1800 lines, most of which (the tarpc glue) goes or becomes
   generated.
2. **Two RPC systems.** The command queue inside, tarpc outside, joined by
   the macro. A change to a service is still one table, but there are two
   transports to understand, debug and test. Each `chibio-api` type is
   encoded in two formats, which the round-trip tests must cover,
   including floats that JSON can't carry (5.6).
3. **`EAGAIN` closes connections.** Today a stalled server (`SIGSTOP`, CPU
   starvation, a long fsync) builds up a queue that drains later. Here:
   - a slow client loses its connection when a reply finds the buffer
     full;
   - a slow subscriber loses its subscription.

   Call connections hold one call at a time, so this doesn't affect them,
   but every closed connection makes the outcome of its pending calls
   unknown. The lock-up tests (testkit `lockups.rs`) must show it doesn't
   cause storms of reconnects or failed script actions.
4. **One dispatcher per listener is a single point of slowness.** An
   `Inline` handler that blocks stalls every connection of that listener.
   Today the blocking pool isolates handlers from each other. That is why
   the rules for `Inline` are strict (5.4) and the reactor's `status` is
   on a lane for now. Mitigations:
   - the debug-build assertion;
   - the supervisor's liveness polls.
5. **Fewer ordering guarantees between callers.** Today all threads of a
   reactor share one connection. Here they have about ten. Requests on
   different connections were never ordered, but on one shared
   connection they were at least read in the order they were sent. The
   adapters are unaffected (`StepLock`); other callers and the RPC service's
   two lanes are (5.4, "Order").
6. **Lanes queue.** Today each request got a thread of its own; here
   requests on one lane wait for each other. The lanes are cut along the
   locks that serialise the work anyway (5.4), so little real waiting is
   added. But a method on the wrong lane is a new way for a stop to be
   delayed, so the classification is part of the contract and reviewed in
   WP0.
7. **More processes.** The datastore and the RPC service are two more processes
   to supervise, adopt and restart: about 3–5 MB RSS each on a 483 MB
   board, two more binaries in the small flash (about 1 GB free), and two
   more crash scenarios. The datastore is a single point of data loss: up
   to one commit interval of all reactors (collector proposal §6.2,
   accepted by the user).
8. **An extra hop for the web's commands:** web → RPC service → reactor.
   Estimated +0.5–1 ms on the device; invisible next to HTTP.
9. **Message size.** Messages above 64 KiB fail, where tarpc accepted
   anything in one frame. Large new payloads must go through the database,
   as `experiment_state` does now. A message can also fail for lack of
   kernel memory (`ENOBUFS`), which tarpc's stream socket never showed.
10. **Captures are binary.** Reading them needs `chibioctl cq-decode`
    (MessagePack to JSON).
11. **Thread-local connections** depend on the threads that use them. A
    thread that ends closes its connection. Since requests are answered by
    long-lived threads, this only affects script and measure threads,
    which live for minutes or more.
12. **The web reads SQLite.** Its reads must follow the reader rules, or a
    read transaction left open grows the WAL. This is collector proposal
    §3.6, not new here, but now the web carries that risk.

What it avoids from today:
* tokio and JSON on the control path;
* thread hand-offs: from three or four per side to at most one, the
  dispatcher to the executor;
* deadlines that come back fresh;
* the in-flight limit of 32 per connection inside the stack;
* the per-second polling of every reactor;
* the history load inside the control processes;
* outside load in front of the stack's own requests (the second listener).

## 10. Complexity

| Aspect | Today | After | |
|---|---|---|---|
| Transport code we own | glue around tarpc (~1800 lines, three hand-kept method lists) | `chibio-cq` (~2500) plus the macro (~300) and hand-written adapters, one method list | larger; more of it is real logic |
| Third-party RPC | tarpc (pinned pre-1.0), tokio-serde, tokio in every process | tarpc and tokio in the RPC service and web only; `rmp-serde` | fewer moving parts on the control path |
| Threads in the HAL per request | 1 (blocking or safety) + 2 tokio hops | 0: every request is answered by a thread that already exists | simpler |
| Ways a request can be in flight | tokio task, blocking-pool thread, safety thread, executor queue | executor queue, worker, own thread | about the same, but explicit per method |
| Processes | supervisor, HAL, N reactors, web | + datastore, + RPC service | more |
| Data paths | reactor ⇄ SQLite, reactor → web via polling | reactor → datastore → SQLite → web, datastore → web | different, not simpler: the collector proposal's trade-off |
| Failure cases to test | today's | + `EAGAIN` closes, + datastore down, + RPC service down, + hello mismatch, + seq gaps, + `TooLarge`, + `ENOBUFS` | more |

**Overall:**
* **Code:** a little larger.
* **Runtime behaviour:** simpler. There are fewer threads, two places per
  process where requests enter, and no hidden async. Every method's class
  is written down.
* **The system as a whole:** more complex. It has two more processes, two
  transports and a subscription protocol.
* **Where the gain is:** what pays for this is the polling and the hand-offs
  that go away. The codec contributes little.

## 11. Implementation plan

**Order.** The review's advice (section 13) is taken:
* **Phase A** adds the command queue, the datastore and the web's
  subscription. The reactors still serve tarpc, and there is no RPC service.
  This removes the polling, the measured cost, and exercises the new
  transport off the safety path.
* **Phase B** then moves the HAL, the reactors and the supervisor to the
  command queue and adds the RPC service.

One large change at a time, each measured.

**Branches.**
* `proposal-rpc-redesign` is the integration branch for this work.
* Each work package runs on its own branch from it (`rpc-wp-<n>-<topic>`),
  in its own worktree, done by a subagent.
* The coordinating session reviews each package and merges it into
  `proposal-rpc-redesign`.
* Nothing is pushed or merged into `master` without the user.

**Models.**
* **Opus** for every package with concurrency, safety or protocol logic:
  WP1, WP2, WP3, WP4, WP5, WP6, WP7.
* **Sonnet** for WP8 (chibioctl), WP10 (docs), WP11 (deploy), and for
  porting existing tests inside the packages. Opus reviews the failures.

### Before sign-off

**V0 device spike (one day).** With the user's OK, after the running
experiment, in `/root/chibio/dev/proposal-rpc-redesign/`, without
actuators and without the hardware lock: the WP1 prototype's benchmark on
the device. It measures:
* the round-trip latency and CPU per call of `SOCK_SEQPACKET` against
  today's tarpc (`latency.rs`);
* the default send buffer and the limit of `SO_SNDBUFFORCE`;
* a 64 KiB message under memory pressure;
* the CPU of MessagePack against JSON for `VarSnapshot` and records.

Its numbers replace the host estimates in sections 3 and 9.

### Phase 0: contracts (needs the user's sign-off)

**WP0 contracts and docs.** Sequential; the coordinating session does it.
* `chibio-api`:
  - `ReactorControl` without `history`, `variable_updates`, `records` and
    `library`;
  - `ControlService` without `experiment_history`, with `library` (paths)
    and `script_info`;
  - the new `DatastoreService` (ingest, `listen`, admin) and `Locate`;
  - `Record.seq` with gaps, and the `records_lost` event.
* The method tables (5.6). For **every** method: command id, class
  (`Inline`, `Deferred` and on which thread, the lane, `OneWay`), `mutate`/`always`/
  `safety`, deadline group, and for `Inline` the locks it takes (file and
  line).
* design.md §2, §3 (rewritten: transport, classes, deadlines, errors),
  §7.6–7.8, §7.11, §9; hal.md "Interface" (deadlines over cq, the
  completion form).
* Bring the collector proposal into this branch.
* Agree with the owner of `proposal-realtime-threads` on the dispatcher's
  priority (5.4) and on the adapters' and executors' threads.
* Done when: the docs are reviewed and the user signs off.

### Phase A: transport, datastore, subscription

**WP1 `chibio-cq` crate.** Opus.

Contents:
* the SEQPACKET bind and connect, `SOCK_CLOEXEC`, `MSG_NOSIGNAL`;
* the header and hello (sent back to back with the first
  request);
* `CqClient` with `std::thread_local!` connections, `CqMux` (`AsyncFd`)
  and `CqListen`;
* the dispatcher with its classes, round-robin fairness, drain before
  close, shutdown, and the second listener;
* `Responder` (`Arc<Conn>` with `OwnedFd`);
* lanes;
* the error mapping.

Tests over real sockets:
* round trips, maximum-size messages, `TooLarge`;
* `EAGAIN` and `ENOBUFS` on a request (not delivered, connection kept);
* `EAGAIN` on a reply (connection closed, waiters see `Unavailable`);
* an expired `mutate` request is not dispatched; `safety` calls are never
  dropped;
* order per connection;
* fairness under one flooding client;
* oversize bodies; hello mismatch;
* peer death;
* reconnect after a server restart (new `instance_id`);
* **draining:** client sends then exits; the server dispatches anyway;
* **a switch-off from a new thread to a stalled server:**
  - the server is stopped;
  - a new thread connects, sends the hello and the off, and exits;
  - the server resumes and applies the off;
* thread exit closes the connection, and thread-id reuse gets no stale
  reply;
* an fd-leak soak (connections opened and closed for an hour of
  simulated load);
* 100 connections (8 reactors);
* a blocked `Inline` handler (the debug assertion fires; other
  listeners keep working);
* `SO_SNDBUFFORCE` without root (falls back with a warning);
* more than 10 queued messages on a connected pair.

Also the latency benchmark (port of `chibio-rpc/tests/latency.rs`).

Done when: all of these pass on the host; clippy is clean.

**WP2 the wire-layer macro.** Opus. After WP1.
* `chibio_service!` generates the ids, classes, request and reply types,
  codecs, the cq dispatch tables and the tarpc services, with the absolute
  deadline (5.6).
* The hand-written adapters for the datastore's service, which phase A
  needs. The others come with phase B.
* `rmp-serde` round trip of every fixture type in `chibio-rpc/tests/common`,
  including float exactness and non-finite floats.
* Done when: all fixtures round-trip in both codecs.

**WP4 datastore.** Opus. Alongside WP2, after WP1.

Collector proposal steps 2–3:
* gaps in `seq` in `ReactorDb`, `records_lost`, duplicates dropped;
* the history merge as a `chibio-store-read` function;
* the `chibio-datastore` binary with the moved `ReactorDb` and the
  committer (never holding the board's lock while writing);
* the board and its window; `listen` and the stream items of 6.1; the incarnation; `EAGAIN` closing a subscription.

Tests:
* the multi-process crash test: kill the reactor, the datastore, or both;
  gaps are marked and nothing is duplicated;
* catching up across a commit;
* a slow subscriber dropped, then catching up with a new `listen` and the
  database, making progress on every attempt.

**WP5 reactor and supervisor on the datastore.** Opus. After WP4.
* Reactor:
  - `DataSink` as a send queue with `ds-send`;
  - `open` and `commit` at the forced points;
  - the state publisher (collector proposal §3.4);
  - the read calls (`history`, `variable_updates`, `records`) removed.

  The reactor still serves tarpc for commands.
* Supervisor:
  - starts and adopts the datastore;
  - the history relay removed;
  - `library` (paths) and `script_info` with its cache;
  - the WAL `TRUNCATE` at the end of an experiment;
  - publishes its health and the reactor list to the datastore (Q3).

**WP8 web and chibioctl on the datastore.** Opus for the web's live
thread, Sonnet for `chibioctl`. After WP5.
* Web:
  - history and records from SQLite plus a short `listen`;
  - the live thread on the subscription, with SSE events unchanged;
  - `stream.rs`'s poller removed;
  - commands still direct to the reactors over tarpc.
* `chibioctl`: `history`, `records`, `updates` and `watch`.
* Done when: the web tests (fake datastore over cq, a test database) and
  the browser app pass. The browser app is checked by hand in the preview
  with the simulator stack.

**WP9a stack tests for phase A.** Sonnet for porting, Opus for failures.
* testkit `StackRig` and the campaign runner start the datastore;
  invariant V9 becomes "increasing, gaps only with a marker".
* `full_stack.rs`, `stack_faults.rs`, `lockups.rs` (T2, `--ignored`) and
  the CI smoke test (`scripts/ci/sim-smoke.sh`).
* New lock-up cases:
  - `SIGSTOP` of the datastore while the reactors append and the web
    streams;
  - the datastore killed during a commit.

**WP11a deploy.** Sonnet.
* `deploy/build.sh`, `deploy.sh`, `fault-campaign.sh` and the systemd
  set-up know the datastore.
* Measure its stripped size and RSS. If the flash or RSS budget is tight,
  propose one multi-call binary for the stack (the user decides).

**V1 host.** The whole host suite, including the `--ignored` T2 suites.
CPU of the stack with 4 simulated reactors and one browser, against
`master`.

**V2 on-device simulator, phase A.** With the user's OK (hardware lock,
own directory, no actuators):
* `deploy/fault-campaign.sh --set device-sim`;
* CPU at idle with 4 simulated reactors and one browser (`pidstat`)
  against the priorities report §3.2;
* flash write volume at a 60 s commit interval against today
  (`/sys/block/mmcblk1/stat`).

Done when:
* the campaign set passes as on `master`;
* CPU at idle is lower (the polling is gone);
* the flash writes are not higher.

### Phase B: the stack on the command queue, and the RPC service

**WP3 HAL on cq.** Opus.
* `HalCore`:
  - the per-lease sequence number (12.1), with its check of every lease
    holder;
  - the completion forms (5.5): re-routing from the job, the synchronous
    wrappers on the `Clock`;
  - `wait_events` with `Responder`s in the `EventHub`, expiring on
    `hal-safety`;
  - the explicit deadline;
  - the join counter for `all_off`, `all_off_everywhere` and `release`.
* `chibio-hal`: `serve_hal` over cq with both listeners; start-up and
  shutdown order unchanged; `chibio-hal-client` over cq.
* Tests:
  - the stale-on scenario in its narrowed form (5.4): the HAL is stopped
    with an expired "on" and an "off" buffered on one connection; on
    resume the "on" is dropped and the "off" applied;
  - a switch-off sent on a fresh connection to a stopped HAL is applied
    on resume.
* Done when: `chibio-hal` tests (`server_sim.rs`) and hal-core tests
  pass, the virtual-clock tests included.

**WP6 reactor and supervisor on cq.** Opus. Alongside WP3, against a fake
HAL until WP3 lands.
* Reactor:
  - `HalClient` and `SupervisorClient` over cq;
  - `serve_reactor` over cq with its classes and lanes,
    replacing the `api-hal` threads and the `off_runtime` helper;
  - signals without tokio.
* Supervisor: its server and clients over cq; spawning and adopting the
  RPC service.
* Done when: `chibio-control/tests/rpc.rs` and the supervisor unit tests
  pass.

**WP7 RPC service.** Opus. After WP2.
* `chibio-rpc`:
  - the generated tarpc servers over `CqMux` clients;
  - `reactors.json.sock` with the device argument;
  - `sysconfig` and `experiment_config`;
  - the in-flight limits and the urgent lane;
  - the absolute deadline from the tarpc request;
  - adoption by the supervisor.
* The web and `chibioctl` point at the RPC service's sockets; their commands
  and routes are unchanged.
* Tests:
  - `chibio-web/tests` against fakes served over cq through the RPC service;
  - the RPC service stopped (`SIGSTOP`) with a `manual_set` buffered: it
    expires;
  - the RPC service killed while the web streams.

**WP9b stack tests for phase B.**
* All T2 suites again.
* New lock-up cases:
  - `SIGSTOP` of the HAL with full buffers;
  - `SIGSTOP` of a reactor while the HAL replies to it (`EAGAIN`, closed
    connection, reconnect without a storm);
  - a reactor with a long `measure` in both workers while a stop arrives.

**WP11b deploy.** The RPC service in the deploy and campaign scripts, as
WP11a.

**WP12 `chibio-script`.** Opus. Phase B, before WP7. The Rhai engine
and the loader of a script's top level move out of `chibio-control` into
`chibio-script`; the reactor uses it unchanged in behaviour (its script
tests pass unchanged). The RPC service's `scripts()` and
`experiment_scripts()` use it; the supervisor parses the experiment's
copies with it at creation. Measure the RPC service's binary size with
Rhai.

**WP13 the phase B restructure (7.4).** Opus. Phase B, after WP12, with
WP7. The datastore is renamed `chibio-datalogger` and loses everything
but the data stream; the RPC server takes over experiment management
(create, end, notes, names, delete, export, lists, state, scripts), the
specialised read calls, `watch_next` and `query`; the supervisor loses
SQLite, Rhai and the experiment lifecycle; the web and `chibioctl` drop
SQLite and the command-queue client and use only the RPC server
(`chibioctl db query`). Measure the supervisor's binary size and RSS
before and after.

**WP14 real-time priorities.** Opus. Phase B, after WP13. Following the
priorities report (`docs/measurements/process-priorities.md` §8, branch
`proposal-realtime-threads`): the supervisor, the HAL and the reactors run
real-time; the datalogger, the RPC server, the web and `chibioctl` don't.
None of the RT processes links tokio or SQLite (user, 2026-12-15). To
settle in the package, on the single core:
* script threads: a user script stuck in a loop must not starve the
  non-RT processes; only the reactor's control and I/O threads RT if its
  structure allows, else the reactors at a low RT priority;
* order: the HAL's executors and watchdog highest, then the supervisor's
  monitoring, then the reactors;
* no priority inversion on the control path: RT processes wait only on RT
  processes there; every RT process logs through the non-blocking writer;
  the forced commits at join, leave and resume wait on the datalogger,
  which is acceptable off the control path;
* the kernel's RT throttle (`sched_rt_runtime_us`) stays, so sshd and the
  way out stay alive.

**WP10 docs.** Sonnet, checked by the coordinating session. Through both
phases:
* design.md, hal.md;
* DEVELOPMENT.md: new processes, `chibioctl cq-decode`, the subscription;
* usermanual.md: configuration of the commit interval;
* FAULT-TEST-PLAN.md: new failure cases;
* openissues.md: the stale-on entry narrowed; the new entries from
  section 9.

### Validation on the device

Only with the user's OK for each step, following the
`deploy-and-run-on-device` skill.

* **V3** the simulator stack on the device for phase B: the device-sim set,
  CPU and latency against phase A.
* **V4** real hardware:
  - the device-h0, h2 and h1 sets of the fault campaign;
  - then a supervised run with the standard scripts on all connected
    reactors (stirring 0.5 with the legacy spin-up, heater within the rules
    of the skill), comparing control output with today's build.
* Done when:
  - the campaign sets pass as they do on `master` today;
  - the latency of a HAL call is lower than today's;
  - there are no new open issues of severity "data" or "safety".

### Order and parallelism

```
V0 ─► WP0 ─► WP1 ─┬─► WP2 ─────────────┐
                  └─► WP4 ─► WP5 ─► WP8 ┴─► WP9a, WP11a ─► V1 ─► V2
                                                                  │
          WP3 ─┐                                                  │
          WP6 ─┼─► WP9b, WP11b ─► V3 ─► V4   (phase B starts after V2)
          WP7 ─┘
WP10 alongside both phases
```

## 12. Decisions

The user signed the design off on 2026-12-15, phase 0 included, with these
answers:

| # | Question | Decision |
|---|---|---|
| Q1 | A separate watchdog process? | No: the watchdog stays a thread in the HAL, unchanged, with no new gate condition |
| Q2 | The RPC service as its own process; `chibioctl --direct`? | Its own process, `chibio-rpc`. No `--direct` mode for now |
| Q3 | Supervisor health and reactor list through the datastore? | Yes |
| Q4 | Codec | MessagePack with named fields |
| Q5 | Order of work | Phase A (transport, datastore, subscription) first, measured, then phase B |
| Q6 | Per-lease sequence number in the HAL | Yes, if it adds no new issues: see 12.1 |
| Q7 | One-day benchmark on the device (V0) | Yes, after the current experiment |
| — | The collector proposal in this branch | Copied as `docs/proposal-data-collector.md`; this document wins where they differ |

Also decided while discussing the design (user, 2026-12-15): the RPC
service is called `chibio-rpc`; a subscription is one `listen` command,
then a one-way stream; a slow web may show stale data; messages are capped
at 64 KiB without fragments; the script library is served as paths; no
thread is created to answer a command; the reactor's `api` lane may wait
for a compile at a join (rare, accepted); the request deadline stays;
scripts are copied into the experiment folder at creation and only their
hashes go into the database; `sysconfig` holds only system-wide settings,
`experiment_config` the per-experiment ones; script parsing moves into
its own crate `chibio-script`; the library's declarations come from the
RPC service's `scripts()` (parsed on every call), an experiment's from
`experiment_scripts()`, written into its database at creation (by the
RPC server after WP13); the datalogger handles only the data stream, the
RPC server all other database work and the experiment lifecycle, the
supervisor only processes (7.4).

**Scripts are never sent over the command queue, nor stored in the
database** (user, 2026-12-15). When the supervisor creates an experiment
it copies the whole script library into `<experiment>/scripts/` (paths
kept, files and directories synced) and records, in the new database and
in the same creation step, each copied file's path, SHA-256 and
declarations (`ScriptInfo`, or the load error). A reactor joins by naming
scripts by path in that copy; it reads the files there and checks each
against the hash in the database (read-only). Only a join and a resume
fail hard on a missing or altered file (the copy might be truncated): the
join is refused, a resumed reactor does not run and shows the error in
its status. Readers that hand out a script's text (the export, the web's
script view) never fail because of it: they put a warning comment line on
top of a file whose hash differs and a placeholder for a missing one. The
run configuration (`ForcedCommit.run_config`, `Loaded.run_config`) holds
names, paths and hashes; `ScriptSource::Inline` is gone, and `chibioctl`
names library paths. Scripts added to the library later are not available
to a running experiment. The hash is for paranoia: it should never
mismatch.

### 12.1 The per-lease sequence number

**What it does.**
* The cq `HalClient` numbers every output request it sends per lease:
  `set_outputs`, `run_pump`, `pulse`, `stop_pumps`. It uses an atomic
  counter per lease in the client, which all threads share.
* The HAL keeps the highest number it has applied per lease. It refuses a
  request with a lower number (`refused: stale`) instead of applying it.
* The number is part of the wire request for these methods, not of the
  `Reactor` trait. The in-process `HalCore` and its callers don't change.

**Why it adds no new issue.**
* **The reactor's senders are already ordered.** Every output request of a
  reactor is sent under the adapters' `StepLock`, and the sender waits for
  the answer before it lets go (`adapters/steplock.rs`). Numbers taken
  under that lock therefore increase in the order the requests are sent.
* **Only abandoned requests are refused.** Two requests on one lease can
  only arrive out of order if the first one's caller gave up (`Timeout`)
  before the second was sent. So a `stale` refusal always goes to a caller
  that has already stopped waiting.
* **Nothing it refuses is lost.** After a failed call the adapters re-send
  their desired state: they record an output as applied only on success
  (`adapters/mod.rs:1018-1030`). A refused request is either superseded
  by the newer one or sent again.
* **It closes the gap the deadline leaves.** A switch-off is never
  expired, so without the number a stale off arriving after a newer on
  would still be applied last. With the number it is refused, and the
  newer request stands. That is also the reactor's latest intent.

**The rule it depends on:** all output requests on one lease come from
senders that are serialised, as the adapters are. `chibio-hal-client` and
`chibioctl` hold leases of their own. WP3 checks every holder of a lease
against this rule. If it finds one that isn't serialised, the number is
left out and the user is told.

## 13. Review

An independent review (2026-12-15) read the draft, this proposal and the
code. Its verdict on the first version: the transport choice is sound
(SEQPACKET, non-blocking sends, a connection per thread, absolute
deadlines), but it wasn't ready for sign-off.

### What it found, and what changed

| # | Finding | Change |
|---|---|---|
| B1 | A 2-thread worker pool could delay switch-offs behind long calls; several HAL safety calls had no class | lanes cut along the existing locks (`measure` on its own lane, the stops on the lifecycle lane); no threads per request (the user); a first classification of every method; `all_off`, `all_off_everywhere`, `release` and `force_release` as `Deferred` with a join counter (5.4) |
| B2 | The dispatcher's heartbeat in the watchdog gate was a new way to cut power, against the user's instruction of 2026-12-11 | removed (section 4, 5.4) |
| B3 | A switch-off could be lost: while a new connection waits for the hello's answer, or when a closing connection's queued requests are dropped | hello sent back to back with the first request; `safety` calls connect within their own deadline; drain before close; tests (5.2–5.4, WP1, WP3) |
| B4 | 512 KiB datagrams need large contiguous kernel memory | 64 KiB messages, no fragments (the user: "plenty"); `experiment_state` read from the database; `ENOBUFS` means not delivered (5.1) |
| B5 | `Inline` handlers weren't lock-free: reactor `status` waits for `host.inner` across compiles | strict rules; `status`, `script_state` and `validate_config` are on the `api` lane; WP0 lists every `Inline` handler's locks (5.4) |
| I1 | The stale-on fix was claimed too broadly | narrowed; the per-lease sequence number is Q6 (5.4) |
| I2 | The tarpc leg rebuilds fresh deadlines in the RPC service | the absolute deadline is carried over tarpc too (5.2, 5.6) |
| I3 | `thread_local::ThreadLocal` neither closes connections at thread exit nor protects a reused thread id | `std::thread_local!`, stale replies discarded, `SOCK_CLOEXEC` (5.1, 5.3) |
| I4 | `EAGAIN` on a call connection practically can't happen; the "not delivered" benefit was oversold | corrected; buffers sized per link (5.1, 5.3) |
| I5 | Responder and fd lifetime | `Arc<Conn>` with `OwnedFd`, removed from `epoll` at shutdown (5.4) |
| I6 | The completion form's details: re-routing, the `Clock`, `wait_events` expiry | written out; expiry on `hal-safety` (5.5) |
| I7 | Pushing the backlog at subscription start can livelock; no `committed` item; no history without a live thread | the backlog stays in the stream: the user wants one `listen` command and no back and forth. A closed connection still makes progress, and the backlog is small; a short `listen` serves one-off reads. New items; committer rule (6.1) |
| I8 | Dispatcher priority not addressed | two listeners and dispatchers; priorities stated (section 4, 5.4) |
| I9 | The 37× factor doesn't carry over; phase A's success test was wrong | measurement caveats; the V0 device spike; success criteria per phase (section 3, 11) |
| I10 | Plan gaps: the RPC service isn't mechanical, sizing too low, deploy and budget missing, coordination with the priorities work, missing tests | Opus for WP7; the macro generates the wire layer only; new estimates; WP11 deploy; WP0 coordination; the missing tests in WP1, WP3, WP7, WP9 |
| minor | The protocol hash is redundant; per-reactor RPC service sockets need the reactor list; `locate.script_dirs` duplicates `library`; NaN in JSON; `MSG_NOSIGNAL` and errno handling | each taken (5.1, 5.2, 5.6, 7.1) |

### Suggestions taken over unchanged

* The review's answers to Q1 (no watchdog process), Q3 (yes), Q4
  (MessagePack) and Q5: reverse the order, so the polling goes first.

### Not taken

* None of the findings was rejected.
* One alternative from the review isn't taken: turning on serde_json's
  `float_roundtrip` and keeping JSON would give much of the codec's
  benefit. The draft asks for a binary format, so MessagePack stays.
