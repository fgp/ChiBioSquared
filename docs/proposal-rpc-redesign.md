# Proposal: a command queue between the stack's processes

Status: **signed off by the user on 2026-12-15** (decisions in section 12),
after an independent review (section 13). Implementation follows
section 11. It works out the user's draft (`docs/rpc-redesign.txt`)
and gives an implementation plan. Phase A's main packages are merged. Phase B was
restructured on 2026-12-15 (section 7.4) and reviewed again the same day
(13.2); after that review the user redesigned the joins (the manager
joins the reactors itself, the supervisor knows nothing about
experiments; 7.4). Its method tables (WP0b) need the user's sign-off
before any phase B code. It changes shared contracts (`chibio-api`,
`chibio-rpc`, which becomes `chibio-manager`, design.md §2, §3, §7, §9,
hal.md).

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

This describes the end state after phase B. Phase A's intermediate state
(the web reading SQLite and subscribing to the datastore itself) is in
6.1, 7.2 and 7.3.

* **Inside the stack** (HAL, reactors, datalogger, supervisor, manager)
  the processes talk through a **command queue**: Unix sockets of
  type `SOCK_SEQPACKET`, one binary message per request, reply or one-way
  message, with a fixed header and a MessagePack body. There is no tokio, no
  JSON, no blocking pool and no tarpc on these paths.
* **Each serving process has one dispatcher thread.** It reads requests from
  all its connections, checks their deadlines and dispatches each one: it
  answers it at once, queues it on the existing thread that will answer
  it (in the HAL: an executor, `hal-maint`), or queues it on a fixed lane
  thread for slow work (reactor, supervisor, datalogger). No thread is ever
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
* **One job per process** (7.4):
  - the **datalogger** (`chibio-datalogger`, phase A's datastore, the
    collector of the collector proposal) receives the reactors' records
    and state as one-way messages, commits them to SQLite and serves a
    live **subscription**. It runs no queries;
  - the **manager** (`chibio-manager`) is the only backend of the outside
    clients and does all other database work: the experiment lifecycle,
    notes, names, lists, history, records, scripts, export. It joins the
    reactors to the experiment and resumes them;
  - the **supervisor** only starts and watches the processes, tells the
    manager when a reactor process starts or ends, and keeps the clock
    trust. It knows nothing about experiments. No SQLite, no Rhai.
* **Outside the stack** (`chibio-web`, `chibioctl`, tools) everything goes
  through the manager, over today's tarpc + JSON. It forwards commands
  over the command queue, answers the experiment and data calls itself,
  and is the datalogger's one subscriber: clients get live data with a
  long poll, `watch_next`. The web and `chibioctl` link neither SQLite nor
  the command queue.
* **One declaration per service.** The `chibio-api` traits stay the
  interface. One macro in `chibio-cq` generates the wire layer from a
  single method list: command ids, classes, deadline groups, codecs and
  the tarpc service. Thin hand-written adapters implement the traits on
  top, for the cq client, the tarpc client and the manager.
* **Order of work:** first the transport, the datastore and the web's
  subscription, which removes the polling, the measured cost (phase
  A). Second, the HAL, reactors and supervisor move to the command
  queue, the manager arrives and the processes are cut along 7.4
  (phase B, section 11).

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

After phase B (7.4):

```
  outside the stack
  ─────────────────
  browser ── HTTP ──► chibio-web ──┐
                                   ├── tarpc/JSON ──► chibio-manager ── metadata, reads ──► experiment.sqlite
  chibioctl ───────────────────────┘                        │
  ───────────────────────────── command queue (cq) ─────────┼─────────────────────────────────────────
  inside the stack                                          ├─ join, resume, run, stop; commands ──► chibio-reactor ×N
                                                            ├─ presence ping; health, list, … ─────► chibio-supervisor
                                                            ├─ flush, open/close_experiment; listen ► chibio-datalogger
                                                            └─ forwarded commands ─────────────────► chibio-hal

  chibio-supervisor ── presence notices (one-way) ──► chibio-manager
                    ── system state (one-way) ──► chibio-datalogger
                    ── ping, status, health ──► reactors, HAL, datalogger
  chibio-reactor ── hardware ops ──► chibio-hal
                 ── time_status ──► chibio-supervisor
                 ── records, state, commit ──► chibio-datalogger ── records, checkpoints ──► experiment.sqlite
```

| Caller | Callee | Over | For |
|---|---|---|---|
| reactor | HAL | cq | the `Reactor` operations of its device; `health`; `wait_events` |
| reactor | supervisor | cq | `time_status` every 2 s |
| reactor | datalogger | cq | `append`, `publish` (one-way); `commit` (request) |
| supervisor | HAL | cq | `health`, `scan`, `devices`, `force_release`, `reset_*` |
| supervisor | reactors | cq | `ping`, `status` |
| supervisor | datalogger | cq | `health`; `publish_system`, its system state (one-way, 6) |
| supervisor | manager | cq | presence notices: a reactor process started or ended (one-way, 7.4) |
| manager | supervisor | cq | `presence_ping` (one-way); forwarding the outside clients' calls (`list_reactors`, `health`, `rescan`, `restart_reactor`, time, `reset_*`), on demand only |
| manager | reactors | cq | `join`, `resume`, `run`, `stop`, `lifecycle_state` (7.4); forwarding the outside clients' commands |
| manager | HAL | cq | forwarding the outside clients' commands |
| manager | datalogger | cq | `flush`, `open_experiment`, `close_experiment`; `listen` (its one subscriber, which brings the system state too) |
| manager | databases | SQLite | experiment metadata (writes), history, records, scripts, export, `query` |
| datalogger | databases | SQLite | records and checkpoints (writes) |
| web, chibioctl | manager | tarpc/JSON | everything |

Nobody inside the stack waits on the manager: the supervisor's presence
notices are one-way and never block it (7.4).

In phase A the datastore takes the datalogger's place, the
supervisor runs the experiment lifecycle and writes its own rows, and the
web reads the databases read-only and subscribes to the datastore
itself; the reactors still serve tarpc, and there is no manager.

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
* `<name>.ext.sock` for the manager, served by a second dispatcher.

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
  `SO_PEERCRED` gives the peer's pid for logs.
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
  phase B: the manager answers it itself, reading the database with
  `chibio-store-read`. It no longer carries script sources (decision of 2026-12-15,
  section 12): only each script's path and hash in the experiment's copy.

  Scripts never travel over the queue (user, 2026-12-15, section 12): the
  library is transferred as paths (7.1), a `join` names scripts by path in
  the experiment's copy of the library, with their hashes, and the run
  configuration in `commit` carries names, paths and hashes. So no message grows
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
  tarpc methods carry, 5.6). A manager that stalls with a request buffered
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
calls in flight: the manager, on tokio. It is `AsyncFd` around the
socket, and a map from request id to waiter.

**A listener connection** (`CqListen`), for subscriptions. It sends the
`listen` command as a one-way message (kind 2), then only receives stream
items until it is dropped. It is blocking; the web's live thread owns
one.

The supervisor's presence notices to the manager (7.4) are one-way
messages from one thread, `sup-presence`, on one connection, so they
arrive in the order they were sent. That thread never waits for the
manager.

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
`cq-dispatch-ext` for the manager's listener, section 4). It runs `epoll`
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
| reactor | `ping`, `variables`, `manual_keepalive`, `lifecycle_state` (phase B) | — | `api` (short calls): `status`, `script_state`, `set_variable`, `manual_set`, `release_manual`, `validate_config`; `lifecycle`: `join`, `leave` (phase B: `join`, `resume`, `run`, `stop` in place of `join`, `join_experiment`, `leave_experiment`, 7.4), `activate_script`, `deactivate_script`, `deactivate_all`; `measure`: `measure` |
| supervisor | — | — | `api`: `time_status`, `list_reactors`, `health`, `rescan`, `confirm_time`, `restart_reactor`, `reset_*` |
| datalogger | `health`, `listen` | — | `store`: `commit`, `flush`, `open_experiment`, `close_experiment` |

The datalogger's `append` and `publish`, the supervisor's
`presence_ping` and the manager's `reactor_presence` (7.4) are
`OneWay`. The manager's cq listener has only `reactor_presence`; its
dispatcher hands it to the manager's tokio runtime. This is phase B's
assignment. The supervisor's `time_status` and `list_reactors` are on
the lane because of the locks they take (rpc-methods.md, lock audit). Phase A's
supervisor (experiment lifecycle, names, notes, `library`,
`script_info`, an `experiment` lane) and datastore (`open`) are in
rpc-methods.md; WP0b writes the phase B tables.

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
* the reactor's and supervisor's `api` lanes run only short calls; the
  manager waits for each lifecycle message's answer before it sends the
  next to that reactor (7.4).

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
  - the manager's ordinary and urgent lanes (a `manual_set` on, then a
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
(section 4). For the real-time children (HAL, reactors) the supervisor's
`health` and `ping` calls (both `Inline`) time out when a dispatcher
hangs, and the supervisor restarts that process, as for any hung child
today. The non-RT children (datalogger, manager) can be starved of
CPU by the RT processes for a while without being broken. The supervisor
judges them by their exit, or by a health timeout much longer than the
RT children's (WP14 sets it; 60 s as a start), so a starved child isn't
killed in a loop.

**Priority.** The stack's dispatcher (`cq-dispatch`) runs real time
(WP14): in the HAL above every reactor thread, so a reactor can't starve
the HAL's intake. The dispatcher for the manager's listener
(`cq-dispatch-ext`) runs at normal priority. The full order is in WP14.

**Start-up and shutdown** stay as they are: bind only once ready (the HAL
after `HalCore::start`). On SIGTERM, or on EOF of the supervisor's pipe
(7.4): stop accepting, `shutdown()` every connection, then the process's
own shutdown (HAL: all-off, watchdog low).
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
* The manager's forwarding: one generic function per service, from tarpc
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
| `chibio-manager` (today's `chibio-rpc`, renamed) | lib: the tarpc services and their async clients, generated from the same tables; bin `chibio-manager`: the manager | the web, `chibioctl`, the manager |

Each table is a `macro_rules!` list that both crates expand: `chibio-cq`
into the cq side, `chibio-manager` into the tarpc side. So the list exists
once, and the control processes don't link tarpc or tokio.

**Values JSON can't carry.** MessagePack can carry NaN and infinity; JSON
can't. The round-trip tests cover what crosses both transports, and the
manager refuses a non-finite float it can't send on, with a clear error.

## 6. The datastore (phase B: the datalogger)

`chibio-datastore` is the collector of the collector proposal, sections
3.1–3.5, with the command queue as transport. In phase B it is renamed
`chibio-datalogger` and keeps only the data stream: the reactors'
experimental data and the supervisor's system state (7.4). That covers:
* records sent without acknowledgement;
* gaps in `seq`, marked with `records_lost`;
* state published as "latest value wins";
* one commit per interval for all devices.

In phase A the supervisor writes its own rows directly. In both phases it
sends its system state through the datastore (`publish_system`, Q3; in
phase B restored by the user on 2026-12-15, after the review revision had
the manager poll the supervisor). Nobody polls the supervisor. In phase B
the manager writes the experiment's metadata.

**The system state** (phase B; user, 2026-12-15). The supervisor
publishes it one-way and non-blocking, like a reactor's `publish`:
states (process states, HAL faults, watchdog and slots, the reactor list,
clock trust, alerts) on change; counters (uptimes, bus and executor
counters) about every 5 s; everything after a (re)connect. The
datalogger keeps the newest in memory, latest wins, and never writes it
to the database; it relays it whether an experiment is open or not.
Events worth keeping (a fault, an alert, a reactor process restart) come
as records with source `system`: committed with the experiment when one
is open, only relayed when none is. When the datalogger is down, nobody
sees live system state; the manager reports the datalogger down from its
broken subscription, and `health` stays available on demand through the
manager's forwarding. The presence notices don't go through the
datalogger (7.4), so joins never depend on it.

The protocol of its §3.2 and §3.4 maps onto the queue as follows (phase
B):

| Call | Class | Kind |
|---|---|---|
| `append(device, folder, records, checkpoint?)` | `OneWay` | one-way; on `EAGAIN` the reactor keeps the batch and retries for a few seconds, then drops it (a gap) |
| `publish(device, state_delta)` | `OneWay` | one-way; latest value wins in the sender, so `EAGAIN` just merges into the next send |
| `publish_system(state, events)` | `OneWay` | one-way, from the supervisor; the state as `publish`, the `system` events retried as `append` |
| `commit(device, folder, records, checkpoint, run_config?)` | lane `store` | request: the forced points; `run_config` (only at a first start, 7.4) is names, paths and hashes, never script text, stored as it comes |
| `listen(ListenRequest)`, then stream items until the client closes | `Inline` | subscription (6.1) |
| `health` | `Inline` | from the supervisor |
| `open_experiment`, `close_experiment` | lane `store` | from the manager |
| `flush` | lane `store` | from the manager before it resumes a reactor (7.4): commit everything held now; the answer comes after the commit |

**The datalogger runs no queries** (collector proposal §3.1; user,
2026-12-15). Phase A's `open(device, folder) -> Loaded`, which reads a
reactor's checkpoint, run configuration and last `seq` from the
database, goes in phase B: the manager reads them after a `flush` and
sends them to the reactor in its resume messages (7.4). `flush` is a
write, not a query: it reads nothing. Before it queues a `flush`, the
dispatcher reads every connection to its current end, so the last
appends of a reactor process that has ended are on the board when the
flush commits. The datalogger also checks nothing against the database:
it stores the run configuration as it comes. Its threads are:
* the dispatcher;
* the lane `store`, for `commit`, `flush`, `open_experiment` and
  `close_experiment`;
* the committer, which commits every `commit_interval`, 60 s by default;
* in phase B, the shutdown writer (7.4).

The committer copies what it commits out of the board under the board's
lock. It never holds that lock while it writes or syncs, so `append`,
`listen` and the stream are never delayed by the flash.

**Another writer in the way** (phase B: the manager's metadata writes
and `query`, 7.4). The datalogger's connections use a busy timeout of
1 s. A commit that still finds the database locked fails; the committer
keeps the records on the board and tries again at the next interval, and
a forced `commit` from a reactor fails with `Unavailable` (its caller
handles that as a datalogger that is down). The board grows meanwhile,
by about 25 records per reactor and minute. A long read transaction
elsewhere doesn't block the datalogger, but the WAL can't be
checkpointed past it and grows until it ends.

### 6.1 The board and its subscriptions

The subscribers are the web and `chibioctl` in phase A, and only the
manager in phase B (7.4). The draft's "board" is the datastore's memory:
* per device, the uncommitted records;
* a **window** of committed records, kept for at least two commit
  intervals;
* the newest state (variables, status, script states);
* the newest system state (memory only, never written to the database).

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
2. **The state snapshot**, if `state` was asked for, with the newest
   system state.
3. **The backlog:** the records the board holds above `after`, per device
   in `seq` order.
4. **Live items**, from then on:

| Item | Content |
|---|---|
| `records` | device, a batch of records in `seq` order |
| `state` | device, a state delta and its version (collector proposal §3.4) |
| `committed` | device, `committed_seq`: everything up to it is in the database. Lets the web drop its copy of uncommitted records |
| `connection` | device, connected or stale (its reactor's link dropped or came back) |
| `system` | the supervisor's system state, as published (latest wins), and its `system` events |
| `gone` | device: no longer in the supervisor's list (phase A only, Q3; in phase B the manager learns this from the supervisor's presence notices) |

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
* **One-off reads use the same command.** Examples in phase A:
  `chibioctl history`, the web's first page load, `GET /reactors/{id}`
  without an open stream. In phase B the manager answers these from
  its own subscription.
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

In phase B also: the datastore's `open` and the `gone` item, and the web's and `chibioctl`'s SQLite and cq client
(7.4).

## 7. Outside clients: the manager and the web

### 7.1 `chibio-manager`

The manager (phase B; named so by the user on 2026-12-15, replacing
"RPC server" and `chibio-rpc`). Its job, its share of the database work
and how it joins the reactors are in 7.4; this section covers the
outside interface. Its own cq listener, `manager.sock`, takes only the
supervisor's presence notices (7.4).

It serves tarpc services, generated (5.6), on its own tokio runtime:
* `control.json.sock`: its own calls (experiments, scripts, data, 7.4)
  and the supervisor's calls it forwards on demand (`list_reactors`,
  `health`, `rescan`, `restart_reactor`, time, `reset_*`);
* `hal.json.sock`: the HAL;
* `reactors.json.sock`: every reactor. Each method gets the device as an
  extra argument, so the manager needs no socket per reactor, and no
  client needs the reactor list to open one.

Forwarded calls go over a `CqMux` to the `.ext.sock` listener of the
process that serves it (section 4), with the caller's absolute deadline
(5.2). Which reactors exist, and so their sockets, the manager learns
from the supervisor's presence notices (7.4). The live system state of
`watch_next` comes through its datalogger subscription (section 6); it
polls nothing (user, 2026-12-15).

It adds two queries, one for the system and one for an experiment. They
are kept apart: nothing per-experiment is in `sysconfig` (user,
2026-12-15).
* `sysconfig() -> {data_root, library_root, library: [{path, name,
  mtime}]}`: the installation. `library` lists the script library as
  paths under `library_root`, the system scripts first. (Phase A's
  `datastore_socket` goes: no client subscribes itself.)
* `experiment_config(experiment) -> {folder, database, scripts_dir,
  scripts: [{path, sha256}]}`: one experiment, read from its folder and
  database. `scripts` is the copy of the library made when the experiment
  was created (the scripts never go into the database, only their hashes).

**The scripts: paths, as the draft says.** Script sources never cross the
queue (user, 2026-12-15: "never"). Clients get paths from `sysconfig` and
`experiment_config`. A script's declarations (title, description,
standard flag, `needs`, `owns`, its variables) need it compiled; the
set-up page needs them before an experiment exists, to show which
scripts conflict. So the script parsing moves out of `chibio-control`
into a crate of its own, `chibio-script` (WP12): the Rhai engine and the
loader of a script's top level, without the reactor's runtime, adapters
or HAL. Two calls give the declarations (user, 2026-12-15):
* `scripts() -> [{path, name, info}]`: the library's scripts, each parsed
  with `chibio-script` on every call. There is no persistent cache,
  because invalidating one is hard; an in-process cache that compares
  each file's modification time is allowed.
* `experiment_scripts(experiment, include_sources) -> [{path, sha256,
  info, source}]`: the scripts of an experiment, read from its database.
  With `include_sources`, `source` is the text of the experiment's copy,
  read from its `scripts/` folder and checked against the hash (a
  mismatch adds a warning comment at the top, see below). This is a tarpc
  call to outside clients, not a command-queue message, so it has no size
  limit.

`info` is a `ScriptInfo` or the compile error. The supervisor's `library`
and `script_info` (phase A) go. In phase B the manager links
`chibio-script` (to parse) and the reactor (to run); the supervisor
doesn't.

The experiment's export (zip) contains the whole `scripts/` folder of the
experiment (user, 2026-12-15).

**A copy whose hash doesn't match, or is missing** (user, 2026-12-15).
The rule: running a script fails hard; handing it out as documentation
never fails. The UI's queries count as documentation, because what they
need from a script (its declarations) was extracted into the database at
creation; the text they show is for reading only. Loading it to run fails
hard: the reactor refuses the `join` (7.4), at a first start as at a
resume, and stays `idle`; the copy might be truncated. The error shows in
the reactor's status and log, and the manager doesn't retry that join on
its own. Queries for the UI and the
export never fail on it: every query that hands out a script's text (the
export, `experiment_scripts` with sources) puts one comment line at the
top of that text, warning that the hash differs from the one recorded at
creation; a missing file in the export becomes a file with only such a
comment.

Whoever creates the experiment (the supervisor in phase A, the
manager in phase B) copies the library into the experiment's `scripts/`
folder, parses each copy and stores its path, hash and declarations (or
the compile error). The source text is never stored in the database.

* **Where it runs.** The supervisor starts it, as a non-RT child (7.4).
  There is no adoption. A manager that is down cuts off the outside
  and stops experiments from being created, ended or resumed (after a
  reactor or a supervisor restart); running reactors go on.
* **Load limits.** It runs in the web's scheduling class (priorities
  report layer 1: nice, autogroup), so outside load is held back before it
  reaches the stack. Towards the stack it allows at most 30 requests in
  flight per target. A burst of outside calls therefore never fills a cq
  buffer. On the tarpc side, tarpc's limit of 32 in flight per connection
  still applies between the web and the manager, so the web keeps its
  guards (`backend.rs`), unchanged. Long polls (`watch_next`, 7.4) count
  against these limits like any call.
* **The urgent lane.** Switch-off calls (class `safety`, and the reactor's
  stops) bypass the manager's limits. On the cq side they use their own
  connection per target, so they never wait behind a full ordinary
  connection. Ordinary and urgent calls are therefore not ordered against
  each other (5.4, "Order"); 12.1 says what this means for the per-lease
  sequence number.

### 7.2 The web

**Phase A:**
* **Commands** (set a variable, manual control, activate, measure, join,
  experiments, time) go to the reactors and the supervisor over tarpc,
  as before.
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

  The per-second poller (`stream.rs`) is gone. The supervisor's health and
  the reactor list come through the datastore (Q3).

**Phase B** (7.4): the web talks only to the manager, over tarpc.
* Commands go to the manager, which forwards them. The tarpc client is
  generated, and the routes are unchanged.
* History and records come from the manager's `history` (paged) and
  `records`.
* The live thread keeps its life cycle and its SSE events, but its source
  is a loop of `watch_next` long polls instead of a `CqListen`. Health and
  the reactor list arrive as `system` items in the same poll.
* The web links neither SQLite nor the command queue.
* **Manual sessions.** The keep-alive every 3 s goes through the
  manager's urgent lane, as today.
* **Its own process.** The web stays a systemd unit of its own
  (`chibiosq-web.service`), not a child of the supervisor (user,
  2026-12-15): nothing gains from moving it. It is non-RT; when the
  manager is down it shows that and retries.

### 7.3 `chibioctl`

`chibioctl` talks to the manager; its commands are unchanged except:
* `history`, `records` and `updates`: in phase A they read the database
  (with `--data-dir`, as `export` does) plus the subscription; in phase B
  they are calls to the manager (`history` paged).
* `watch` (new) prints the live data: the subscription in phase A, a loop
  of `watch_next` in phase B.
* `db query` (phase B, 7.4): the expert SQL interface.

When the manager is down, `chibioctl` can't reach the stack (no
`--direct` mode, decision Q2). `chibio-hal-client` talks to the HAL over
cq for diagnosis.

**Offline mode** (phase B). Some things must work without the stack:
`export` and `db query` on the database file, for example after a crash
or on a copied data folder. `chibioctl --offline <command>` runs the
manager's binary as a one-shot, `chibio-manager --offline <command> --data-dir
…`, found next to `chibioctl`, and passes its output on. The one-shot does
the work with the manager's own code and exits; it serves nothing. It
refuses to run while the manager's lock file is held, so a running
stack never gets a third writer this way. This keeps `chibioctl` free of
SQLite and Rhai, and offline and online use one implementation. (Not
chosen: linking SQLite into `chibioctl` for this mode only, a second copy
of the export and query code.) Without `chibio-manager` on the machine (a
`chibioctl` copied elsewhere) there is no offline mode.

### 7.4 Phase B restructure: datalogger, manager, small supervisor

Decided with the user on 2026-12-15, and revised after the review of
phase B the same day (13.2; the user's decisions B1 and B2 there). Later
that day the user redesigned the joins: the manager joins the reactors
itself, and the supervisor knows nothing about experiments. Where this
section differs from older text, it wins. The phase B method tables in
`docs/rpc-methods.md` (WP0b) follow from it and were signed off by the
user on 2026-12-15, with decisions on the points 7.4 left open (listed
there); the system state through the datalogger (section 6) was decided
then too.

**One job per process.**

| Process | Job | SQLite | Real time (WP14) |
|---|---|---|---|
| `chibio-datalogger` (phase A's datastore, renamed) | the data stream only: appends, state publishes, the supervisor's system state (memory only), commits, the live subscription. It runs no queries | writes | no |
| `chibio-manager` (the manager) | everything else about experiments and the database: create, list, notes, names, end, delete, export, history, records, scripts, `query`; joins and resumes the reactors; the outside clients' only backend | reads and writes | no |
| `chibio-supervisor` | starts and stops the processes (HAL, reactors, datalogger, manager) and watches them; tells the manager when a reactor process starts or ends; publishes its system state to the datalogger; clock trust | none | yes |
| `chibio-hal`, `chibio-reactor` | as before | none | yes |
| `chibio-web` | UI, only through the manager; its own systemd unit (7.2) | none | no |
| `chibioctl` | command line, only through the manager (offline mode: 7.3) | none | no |

The supervisor shrinks to what a monitoring process that must not fail
needs: no SQLite, no Rhai, and no experiment state at all: no joins, no
checkpoints, no experiment lifecycle. It starts a reactor process for
every present device, as today. It never calls the manager and never
waits on it; its only messages to it are one-way presence notices. Its
system state goes one-way to the datalogger (section 6); nobody polls
it.

#### The experiment lifecycle runs in the manager

The current-experiment pointer (a file in the data root) is written only
by the manager. The experiment database holds a `members` table: per
chosen device, the scripts of its first start (names, paths, hashes,
which to activate) and whether it has left.

*Create*, in this order:
1. the manager builds the experiment in a temporary folder: the
   database, the copy of the library in `scripts/`, each copy parsed
   (`chibio-script`) with its path, hash and declarations stored, and the
   `members` table; it syncs the folder and renames it into place;
2. it sets the current-experiment pointer. From here on the experiment
   exists; the next steps are what the manager does at its start anyway
   (below);
3. it tells the datalogger to open the experiment (`open_experiment`,
   idempotent);
4. it joins the reactors of the chosen devices that are present (below);
   the others join when their reactor appears. `create_experiment`
   answers after step 3; the joins run in the background, their errors
   in each reactor's status.

*Leave* (one device, `leave_device`): the manager marks the device as
left in `members`, then sends its reactor `stop`. *Add* (`add_device`):
a new `members` row, then the join as for a late device.

*End*, in this order:
1. the manager writes an "ending" mark into the database (one row);
   from now on it joins no reactor to this experiment;
2. it sends `stop` to the reactor of every device (the reactors make
   their forced commits);
3. it tells the datalogger to close the experiment;
4. it writes the end;
5. it clears the current-experiment pointer;
6. it runs the WAL `TRUNCATE` checkpoint, now that the datalogger has
   closed the database.

*Half-created and half-ended experiments* (user, 2026-12-15). If the
manager dies in the middle, it finds what is left at its next start, and
whenever a client lists experiments:
* *half-created:* a temporary folder, or an experiment folder in place
  without an end that isn't current (died between steps 1 and 2);
* *half-ended:* an experiment with the "ending" mark and no end, or with
  an end that is still current.

`experiments()` marks them, and the UI shows them with a clean-up action,
`cleanup(experiment, finish | discard)`:
* *finish* completes the cut-off operation: for a half-created
  experiment, steps 2–4 of create (refused while another experiment is
  current); for a half-ended one, the remaining steps of end, all of
  which may be repeated;
* *discard* deletes a half-created experiment. A half-ended one has data,
  so it can only be finished; deleting it afterwards is the normal
  `delete_experiment`.

Nothing is repaired automatically. Until the user finishes a half-ended
experiment, the reactors that are still running it go on.

#### The reactor's states

(User, 2026-12-15.) The manager sends these messages to the reactor
directly, not through the supervisor. Each is a request on the reactor's
`lifecycle` lane, and the manager waits for its answer before it sends
the next one to that reactor.

```
idle ──join──► loaded ──resume × 0..n──► loaded ──run──► running
 ▲                │                                         │
 └──── stop ──────┴──────────────── stop ───────────────────┘
```

* **`idle`**: no experiment; manual control is allowed. A new reactor
  process starts here. A `join` ends every manual session first.
* **`loaded`**: a join was accepted: the scripts are checked and
  compiled, but nothing runs, no output is driven and manual control is
  refused. It takes resume chunks.
* **`running`**: the scripts run, as today, and manual control of the
  resources no active script owns. `join` and `resume` are refused.
* **`stop`**, from any state: every script thread is shut down, all
  state is reset and the HAL leases are released (outputs off); the
  reactor is `idle` again, ready for a new join or manual control. From
  `running` it first makes its forced commit with its final checkpoint,
  as a leave does today.

The messages:
* **`join(experiment, generation, scripts)`**, only in `idle`: the
  experiment's folder; a join generation chosen by the manager (a random
  64-bit number per join, so it never repeats across manager restarts);
  the scripts by name, path in the experiment's copy and SHA-256, and
  which to activate at a first start. A missing file or a hash mismatch
  is a hard error (7.1): the join is refused and the reactor stays
  `idle`.
* **`resume(experiment, generation, index, part)`**, only in `loaded`:
  one chunk of the checkpoint to restore, for example one script's
  persistent state, a slice of the variables, or the active set; one of
  them (index 0) also carries the next `seq` to use. There are several
  so that each message stays under the 64 KiB limit (5.1) even with a lot
  of state (user, 2026-12-15); a script whose state alone is too large is
  split by keys. Chunks split only between values: a single value is at
  most `MAX_VALUE_BYTES` (about 4 KiB), refused where it is set
  (`set_variable`, `manual_set`, a script's write; user, 2026-12-15).
* **`run(experiment, generation, chunks)`**, only in `loaded`: `chunks`
  is the total number of resume chunks. The reactor refuses it, and stays
  `loaded`, unless it received every chunk from 0 to `chunks - 1`
  exactly once; the manager then sends `stop` and starts over. With no
  chunks it is a first start: the reactor makes its forced `commit` with
  the run configuration and a first checkpoint, then starts the scripts
  to activate, numbering records from 1. With chunks it restores the
  active scripts, their state and the variables, numbers records from
  the `seq` it was given, and makes a forced `commit` with its first
  checkpoint after the resume. If the forced commit fails, `run` fails
  and the reactor stays `loaded`.
* **`stop(experiment, generation)`**; in `idle` it answers `Ok`.
* **`lifecycle_state() -> {phase, experiment, generation}`**, `Inline`:
  what the manager asks before it acts.

Every message but `lifecycle_state` carries the experiment and the
generation; one that doesn't match what the reactor holds is refused, so
a delayed message, from an earlier join or from a manager before its
restart, can't act. The reactor never opens the database and asks the
datalogger for nothing.

#### Where the resume state comes from

From the manager. Before it reads, it asks the datalogger to commit
everything it holds (`flush`, section 6: a write, not a query; the
datalogger reads nothing). Then it reads from the database the device's
newest checkpoint (variables, persistent script state, active scripts)
and the highest `seq` stored for the device, cuts the checkpoint into
resume chunks and gives the reactor that `seq` plus one. The reactor
continues after every stored record, so no `seq` collides. A crash loses
at most what happened since the last checkpoint, as always.

If the datalogger is down, the `flush` fails; the manager tries again
every second, and the reactor stays `idle` meanwhile. Records the
datalogger hadn't committed when it went down are a gap anyway (6.1).

#### Presence: the supervisor tells the manager

(User, 2026-12-15.)
* **Notices.** When the supervisor starts or restarts a reactor process,
  or one ends, it sends the manager `reactor_presence(device, present |
  gone)`: one-way, non-blocking like every cq send. The supervisor never
  waits. A notice carries only the device and that state, no number of
  the process. If the send fails (manager down, `EAGAIN`), the
  supervisor tries again about once a second until it goes through. Only
  the newest state per device matters, so pending notices are coalesced.
  One thread sends them, on one connection, so they arrive in order.
* **The manager's start.** The manager sends the supervisor
  `presence_ping` (one-way), and repeats it each second until the send
  goes through. The supervisor then sends the presence of every reactor
  it runs once more, with the same retry. That covers notices lost while
  the manager was down. The manager doesn't poll the reactors.
* **Repeated notices are harmless.** The manager acts on what the
  reactor says it is, not on the notice, so a notice sent twice, or
  re-sent after a ping, changes nothing.

#### What the manager does with a reactor

On every `present` notice, the manager asks the reactor its
`lifecycle_state` and acts on it:
* `idle`, and the device belongs to the current experiment (a member, not
  left, the experiment not ending): `flush`, read, `join`, the resume
  chunks, `run`;
* `loaded`: `stop`, then as for `idle`. A manager that died in the middle
  of a resume leaves a reactor here;
* `running` the current experiment: nothing; the manager keeps its
  generation for later messages;
* `running` an experiment the device no longer belongs to (it left, or the
  experiment isn't current and isn't half-ended): `stop`;
* `idle` otherwise: nothing.

For each device the manager runs one such sequence at a time: a notice
that arrives meanwhile makes it ask the state again afterwards. When a message fails (timeout, refused, connection lost), it
asks the state again after a second and acts on that, except after a
join refused for a script error, which waits for the next notice.
On `gone` it stops working on that device.

**The cases.**
* *A reactor crashes:* the supervisor restarts it and notices the
  manager; the reactor is `idle`, so the manager joins and resumes it.
* *A late device:* the same; without a checkpoint it is a first start.
* *The supervisor dies:* the whole stack restarts (B1, below); the
  manager's start ping brings the presence of every reactor, and the
  manager joins those of the current experiment.
* *The manager restarts while reactors run:* its ping brings the
  presence; running reactors are left alone, one left `loaded` gets
  `stop` and a fresh join.

**Accepted** (user, 2026-12-15): a crashed reactor stays `idle` until the
manager rejoins it; if the manager is badly broken, nothing resumes,
after a reactor crash or a supervisor restart. Running reactors go on
without it.

#### When processes die or stop

* *A reactor dies:* the supervisor restarts it and sends the manager a
  presence notice; the manager joins and resumes it (above).
* *The supervisor dies* (expected only if someone kills it): everything
  restarts. No adoption: the adoption code goes. The children shut down
  through the pipe (below); outside systemd the new supervisor first
  terminates the holders of the stack's lock files. The new supervisor
  starts the processes; the new manager's presence ping brings every
  reactor's presence, and it joins and resumes them (above). The outputs are off for those seconds and the stirrer
  goes through its spin-up again; accepted. Because the HAL stops too, the
  watchdog pin stops toggling and the reactors lose power (hal.md, "a
  clean HAL shutdown"): a supervisor death is a power cycle of all
  reactors, followed by boot-wait, scan and re-initialisation. Accepted
  and signed off by the user (2026-12-15, review finding B1): a crash of
  the small supervisor is not expected, the cut lasts seconds, and after
  something that odd a harder reset is welcome. This is the one deliberate
  exception to "no new power cuts".
* *Children die with the supervisor* (user, 2026-12-15), also outside
  systemd. Not `PR_SET_PDEATHSIG`: it fires when the *thread* that
  started the child exits, and the supervisor starts children from
  several threads. Instead a pipe:
  - the supervisor creates it once at start with `pipe2(O_CLOEXEC)` and
    keeps the write end, which no child ever inherits;
  - for each child it `dup2`s the read end onto a fixed fd number (3) just
    before `exec` and passes `--parent-pipe 3`; every other fd is
    `CLOEXEC`;
  - in the child a small thread of its own blocks in `poll` on that fd. It
    doesn't depend on the dispatcher, which may be the thing that hangs.
    On EOF it starts the same shutdown as SIGTERM (the HAL switches all
    outputs off first).
  A child that ignores the EOF (hung) is bounded by the unit's stop
  timeout, then SIGKILL; for the HAL, a SIGKILL stops the watchdog pin, so
  the reactors lose power.
* *The unit* uses `KillMode=mixed`: systemd sends SIGTERM to the
  supervisor only, and SIGKILL to whatever is left in the control group
  after `TimeoutStopSec`. On SIGTERM the supervisor stops the children in
  order: the manager; the reactors, each sending its final
  checkpoint; the datalogger; the HAL (all-off, watchdog low). Then it
  exits. After a supervisor crash nobody sends the children a signal: the
  pipe stops them. `RuntimeDirectoryPreserve=yes`, there for adoption,
  goes.
* *A reactor's last message* is its final checkpoint batch: an `append`
  with the checkpoint, after its last records. It then closes its
  connection. It makes no forced `commit` at shutdown: the datalogger may
  already be stopping.
* *The datalogger commits as much as it can when it is told to stop*
  (SIGTERM or the pipe's EOF; user, 2026-12-15). After a crash all
  children learn of it at the same moment, so the reactors' last appends
  may still be on their way. The datalogger:
  1. refuses any forced `commit` from then on at once (`Unavailable`), so
     no caller hangs on it;
  2. commits everything it holds, with the newest checkpoints;
  3. hands each append batch that still arrives to a dedicated writer
     thread, which writes it in a transaction of its own (up to 64
     records; with WAL and `synchronous=NORMAL` a commit costs no fsync);
  4. when every reactor's connection has reached its end, or after 30 s,
     runs a `PASSIVE` WAL checkpoint, which doesn't wait for readers and
     ignores busy, and exits.
* *The datalogger restarts:* it reads the current-experiment pointer
  itself (a file, not a query); nobody reopens anything. Its uncommitted
  records are lost and marked as a gap. While it is down the web shows no
  live system state, and the manager reports it down; the supervisor
  sends its full state again when it reconnects.
* *The manager down:* no experiment can be created or ended and the UI
  is cut off; running reactors go on. A reactor that restarts meanwhile
  stays `idle` until the manager is back; the supervisor's notice waits
  for it (retried each second), and so does the manager's start ping.

#### The database

**Two writers on the experiment database:** the datalogger (records,
checkpoints) and the manager (metadata: creation, notes, names,
members, end; and `query`). SQLite serialises them; the manager's own writes are
short single-row transactions. What a longer one does to the datalogger is
in section 6 ("Another writer in the way").

**`query(sql, params) -> {columns, rows}`**, an expert interface, exposed
as `chibioctl db query` (the device's own `sqlite3` is too old to open the
databases). It runs the SQL as given, on tokio's blocking pool with a
read-write connection of its own per call, with no limits and no
safeguards; careful use is up to whoever runs it (user, 2026-12-15). A
long write in it makes the datalogger's commits fail busy and its board
grow; a long read grows the WAL (section 6). The web doesn't use it. Its
help text and the docs say so.

**The reactor links no SQLite** (user, 2026-12-15). It only ever receives
script paths and hashes in its `join` and, for a resume, the checkpoint
and next `seq` in its `resume` chunks; it never opens the database, not
even read-only.

#### The calls for clients

tarpc/JSON, specialised: `experiments()`, `experiment(folder)`,
`experiment_state`, `experiment_scripts(experiment, include_sources)`,
`scripts()`, `sysconfig()`, `experiment_config`, `records(device, after,
limit, filter)`, `history(device, query, page)`, `export(...)`, and the
writing calls `create_experiment`, `end_experiment`, `set_notes`,
`set_name`, `delete_experiment`, `cleanup`; commands to the HAL, the
reactors and the supervisor forwarded as before.

`history` is paged: each answer carries at most one page (WP0b sets its
size) and a cursor for the next. V3 measures a page's time and CPU on the
device.

**Live data: `watch_next(cursor, max_wait) -> {items, cursor} | reload`**,
a long poll, since tarpc has no server-side streams. The manager is the
datalogger's one subscriber and keeps a short window of recent items
(records, state, committed, connection, system), plus the presence
notices and whether its subscription is up. It polls nothing and holds
no state per client.
* *The cursor:* per device the last `seq` delivered; a counter over all
  items of the manager's window, which every item gets in turn; the
  manager's epoch (random per start); and the datalogger's incarnation. It
  continues from where `history` or the last batch ended, so the joining
  of committed and live data happens in one place.
* *Reload:* a cursor whose counter is older than the window, or with an
  old epoch or incarnation, gets `reload`: the client reads `history`
  from its per-device `seq`s and starts again with a fresh cursor.
* *`max_wait`* is at most 10 s, well below the tarpc deadline of the call,
  so an empty poll ends with an answer, not a timeout.
* Long polls count against the in-flight limits (7.1).

The web keeps its SSE events to the browser unchanged on top of it.

## 8. Threads, before and after

After phase B:

| Process | Today | After |
|---|---|---|
| HAL | 2 tokio workers, blocking pool (one thread per request in progress), up to 64 safety threads, executors, hal-safety, hal-maint, hal-watchdog | `cq-dispatch`, `cq-dispatch-ext`, executors, hal-safety, hal-maint, hal-watchdog, pipe watcher |
| reactor | 2 tokio workers, helper runtime, blocking pool, `api-hal` per lifecycle call, coordinator, adapters, scripts, measure, script-completions, shutdown | `cq-dispatch`, `cq-dispatch-ext`, lanes `api`, `lifecycle`, `measure`, coordinator, adapters, scripts, measure, script-completions, `ds-send` (records and state to the datalogger), shutdown, pipe watcher |
| supervisor | 2 tokio workers, helper, blocking pool, sup-* | `cq-dispatch`, `cq-dispatch-ext`, lane `api`, `sup-presence` (presence notices, 7.4), `sup-publish` (system state, 6), sup-* |
| datalogger | — | `cq-dispatch`, `cq-dispatch-ext`, lane `store`, committer, shutdown writer, pipe watcher |
| manager | — | tokio (2 workers, blocking pool for SQLite and `query`), `cq-dispatch` (presence notices), pipe watcher |
| web | tokio | tokio, live thread |

Every thread in the stack's control processes (HAL, reactors,
supervisor, datalogger) exists for the life of the process (or of its
script or measurement, as today); none is created per request.

There is no tokio left in the HAL, the reactors, the supervisor or the
datalogger. The reactor keeps `tokio::signal` only for SIGTERM; a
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
   adapters are unaffected (`StepLock`); other callers and the manager's
   two lanes are (5.4, "Order").
6. **Lanes queue.** Today each request got a thread of its own; here
   requests on one lane wait for each other. The lanes are cut along the
   locks that serialise the work anyway (5.4), so little real waiting is
   added. But a method on the wrong lane is a new way for a stop to be
   delayed, so the classification is part of the contract and reviewed in
   WP0.
7. **More processes.** The datalogger and the manager are two more
   processes to supervise and restart: about 3–5 MB RSS each on a 483 MB
   board, two more binaries in the small flash (about 1 GB free), and two
   more crash scenarios. The datalogger is a single point of data loss: up
   to one commit interval of all reactors (collector proposal §6.2,
   accepted by the user).
8. **An extra hop for the web's commands:** web → manager → reactor.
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
12. **Two writers and a reader outside the datalogger.** The manager
    writes metadata and runs `query` and the history reads; a long
    transaction there makes the datalogger's commits fail busy or grows
    the WAL (section 6). In phase A the web reads SQLite itself and
    carries that risk (collector proposal §3.6).
13. **A supervisor death is a power cycle** of all reactors (7.4, B1),
    where today the children run on and are adopted. Accepted by the
    user.
14. **The manager is on the path to resuming experiments.** After a
    reactor crash or a supervisor restart, only the manager joins and
    resumes the reactors; while it is down or badly broken, they stay
    idle (7.4). Accepted by the user.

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
| Third-party RPC | tarpc (pinned pre-1.0), tokio-serde, tokio in every process | tarpc and tokio in the manager and web only; `rmp-serde` | fewer moving parts on the control path |
| Threads in the HAL per request | 1 (blocking or safety) + 2 tokio hops | 0: every request is answered by a thread that already exists | simpler |
| Ways a request can be in flight | tokio task, blocking-pool thread, safety thread, executor queue | executor queue, worker, own thread | about the same, but explicit per method |
| Processes | supervisor, HAL, N reactors, web | + datalogger, + manager; the supervisor smaller, no adoption | more, each simpler |
| Data paths | reactor ⇄ SQLite, reactor → web via polling | reactor → datalogger → SQLite → manager → web, datalogger → manager → web | different, not simpler: the collector proposal's trade-off |
| Failure cases to test | today's | + `EAGAIN` closes, + datalogger down, + manager down (also mid-create, mid-end and mid-resume), + presence notices lost, + hello mismatch, + seq gaps, + `TooLarge`, + `ENOBUFS` | more |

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
  subscription. The reactors still serve tarpc, and there is no manager.
  This removes the polling, the measured cost, and exercises the new
  transport off the safety path.
* **Phase B** then moves the HAL, the reactors and the supervisor to the
  command queue, adds the manager and cuts the processes along 7.4.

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
  WP1, WP2, WP3, WP4, WP5, WP6, WP7, WP12, WP13a–c, WP14.
* **Sonnet** for WP8 and WP13c (chibioctl), WP10 (docs), WP11 (deploy), and for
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

### Phase B: the stack on the command queue, and the manager

Phase B follows 7.4 as revised after the second review (13.2) and the
user's redesign of the joins.

**WP0b phase B contracts.** The coordinating session. First in phase B;
no phase B code before the user signs it off. Signed off by the user on
2026-12-15. In `docs/rpc-methods.md`:
* the reduced supervisor: `list_reactors`, `health`, `rescan`,
  `restart_reactor`, time, `reset_*` (forwarded on demand, never
  polled), and the one-way `presence_ping`;
  what goes (experiment lifecycle, names, notes, `library`,
  `script_info`, the `experiment` lane);
* the manager's cq listener: the one-way `reactor_presence(device,
  present | gone)`;
* the reactor: `join`, `resume`, `run`, `stop` and `lifecycle_state` in
  place of `join`, `join_experiment` and `leave_experiment`; their
  arguments, the refusals (wrong phase, wrong experiment or generation,
  chunks missing or repeated) and the split of a checkpoint into resume
  chunks of at most 64 KiB, between values of at most `MAX_VALUE_BYTES`;
* the datalogger: without `open`; `publish_system` and the `System` item
  kept (system state in memory only); `flush`; `commit` refused while
  draining;
* `validate_config`: a reactor call during the experiment's set-up; the
  reactor can no longer read the hashes from the database, so the manager
  passes the scripts' paths and hashes with it (it has them);
* the manager's calls: the client calls of 7.4, `history` paging,
  `watch_next` and its cursor, `query`, `cleanup`, the offline commands;
* the `members` table and the "ending" mark in the experiment database.
* Done when: the user signs the tables off.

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
    on resume;
  - a switch-off (`set_outputs` with all levels 0, `run_pump` with
    duration 0, `stop_pumps`, `release`) is never refused as stale (12.1).
* Done when: `chibio-hal` tests (`server_sim.rs`) and hal-core tests
  pass, the virtual-clock tests included; the lease-holder check of 12.1
  is written down, the manager's forwarding included.

**WP13a the small supervisor.** Opus. After WP0b, before WP6.
* Adoption removed; `RuntimeDirectoryPreserve` goes.
* The pipe (7.4): `pipe2(O_CLOEXEC)`, the read end on fd 3 for every
  child, a watcher thread in each child that doesn't depend on its
  dispatcher.
* The unit file: `KillMode=mixed`; the stop order manager,
  reactors (final checkpoint batch), datalogger, HAL; the web stays its
  own unit.
* The datastore renamed `chibio-datalogger`; its stop sequence (7.4):
  forced commits refused while draining, the shutdown writer, the wait of
  up to 30 s for every reactor's end of stream, the `PASSIVE` checkpoint.
  The reactor's final checkpoint batch as its last message, no forced
  commit at shutdown.
* No experiment state in the supervisor's process management: it holds
  no joins and no checkpoints, and starts a reactor process for every
  present device. Its phase A experiment code (lifecycle, SQLite, Rhai)
  stays only as the interim caller of the reactors, as today, until WP13b
  moves it to the manager and deletes it.
* The presence notices (7.4): `reactor_presence(device, present | gone)`
  at every start, restart and end of a reactor process, sent one-way by
  `sup-presence`; retried about once a second while the send fails,
  coalesced to the newest state per device; on `presence_ping` the
  presence of every reactor once more.
* The system state (section 6): `sup-publish` sends `publish_system`
  one-way, states on change, counters about every 5 s, everything after a
  (re)connect, `system` events retried as an `append`; the datalogger
  keeps the newest in memory, relays it with or without an experiment,
  and commits the events only with an open experiment.
  `SystemHealth.experiment` goes.
* Non-RT children judged by exit or the long health timeout.
* Tests: supervisor killed (`SIGKILL`): every child exits through the
  pipe, the HAL switches off first, the stack comes back; the notices
  against a fake manager listener: one per start, restart and end, in
  order; with the listener absent, nothing blocks and the newest state
  per device arrives within about a second once it appears; a ping brings
  every reactor's presence; with the datalogger absent `sup-publish`
  never blocks, and after it appears the full state arrives; a fault
  published with no experiment open is relayed and not stored, with one
  open it is committed; the datalogger stopped under load (8
  simulated reactors appending): nothing that reached it before the end
  of its stream is lost, and it exits within the bound; a forced `commit`
  during the drain is refused at once.
* Done when: these tests and the supervisor's and datalogger's existing
  tests pass on the host.

**WP6 reactor and supervisor on cq.** Opus. After WP13a, alongside WP3,
against a fake HAL until WP3 lands.
* Reactor:
  - `HalClient` and `SupervisorClient` over cq;
  - `serve_reactor` over cq with its classes and lanes,
    replacing the `api-hal` threads and the `off_runtime` helper;
  - signals without tokio.
* Supervisor: its server (lane `api`) and clients over cq.
* Done when: `chibio-control/tests/rpc.rs` and the supervisor unit tests
  pass.

**WP12 `chibio-script`.** Opus. Phase B, before WP7. The Rhai engine
and the loader of a script's top level move out of `chibio-control` into
`chibio-script`; the reactor uses it unchanged in behaviour (its script
tests pass unchanged). The manager's `scripts()` and
`experiment_scripts()` use it, and the experiment's creation (the
supervisor until WP13b, then the manager). Measure the manager's
binary size with Rhai.

**WP7 manager.** Opus. After WP2 and WP12.
* `chibio-manager`:
  - the generated tarpc servers over `CqMux` clients, for the HAL, the
    reactors and the supervisor's remaining calls;
  - `reactors.json.sock` with the device argument;
  - `sysconfig` and `experiment_config`;
  - the in-flight limits and the urgent lane;
  - the absolute deadline from the tarpc request;
  - started by the supervisor as a non-RT child (no adoption).
* The web and `chibioctl` point at the manager's sockets for commands;
  their routes are unchanged.
* Tests:
  - `chibio-web/tests` against fakes served over cq through the manager;
  - the manager stopped (`SIGSTOP`) with a `manual_set` buffered: it
    expires;
  - the manager killed while the web streams.

**WP13b the experiment lifecycle in the manager.** Opus. After WP6
and WP7.
* Create, leave, end, notes, names, delete, export, lists,
  `experiment_state` in the manager, in the order of 7.4; the
  current-experiment pointer; the `members` table and the "ending" mark.
* The reactor's state machine (7.4): `idle`, `loaded`, `running`;
  `join`, `resume`, `run`, `stop`, `lifecycle_state`; the experiment and
  generation check on every message; `run` refused unless every chunk
  came exactly once; the first start's forced commit.
* In the manager: the presence listener (`reactor_presence`), the start
  ping, the state query and what follows from it (7.4); `flush`, then the
  newest checkpoint and highest `seq` from the database, cut into resume
  chunks below 64 KiB; `stop` for leave and end; one sequence per device
  at a time, retried on failure.
* `MAX_VALUE_BYTES` (its number settled here, about 4 KiB): a larger
  value refused by `set_variable` and `manual_set`, and a script error
  for a script that writes one to a variable or its persistent state.
* Half-created and half-ended detection; `cleanup(finish | discard)`.
* The WAL `TRUNCATE` at the end, after the datalogger closed.
* The supervisor loses SQLite, Rhai and its lifecycle code. Measure its
  binary size and RSS before and after.
* Tests:
  - a reactor killed while `running`, while `loaded` and in the middle of
    the resume chunks: it comes back `running` from the newest
    checkpoint, its records continue after the highest stored `seq`
    without a duplicate;
  - the manager killed in the middle of a resume: at its restart the
    reactor left `loaded` gets `stop` and a fresh join; running reactors
    are left alone;
  - the manager killed after each step of create and of end: the next
    start finds and marks the experiment, joins nothing for a half-ended
    one, and both clean-up actions work;
  - presence lost while the manager is down: a reactor restarted
    meanwhile is joined after the manager's start ping;
  - a late device: joined, as a first start, when its reactor appears;
  - the supervisor killed during an experiment: after the restart every
    reactor resumes from its newest checkpoint;
  - a resume larger than 64 KiB (many variables, a large script state):
    it arrives in chunks and is restored exactly; a missing or repeated
    chunk makes `run` refused, and the manager starts over;
  - a delayed message with an old generation is refused;
  - a value above `MAX_VALUE_BYTES` is refused by `set_variable`,
    `manual_set` and a script's write;
  - the datalogger down at a resume: the manager retries `flush`, the
    reactor stays `idle` until it works;
  - a reactor killed by the kernel at the `RLIMIT_RTTIME` hard limit (a
    spinning script with the demotion disabled, WP14): it is restarted,
    rejoined and resumed from its last checkpoint.
* Done when: these tests and the full-stack tests (`full_stack.rs`, with
  the experiment calls now on the manager) pass on the host.

**WP13c live data, reads and the clients.** Opus for the manager,
Sonnet for `chibioctl`. After WP13b.
* The manager as the datalogger's one subscriber; `watch_next` with its
  window and cursor; the `System` items from the subscription handed out
  as `WatchItem::System`, and `Datalogger {up}` when the subscription
  breaks or comes back; no polling of the supervisor; `open` and the
  `Gone` item removed from the datalogger.
* `history` (paged), `records`, `query`.
* The web on the manager only: the live thread on `watch_next`, SSE
  events unchanged, no SQLite, no cq client.
* `chibioctl` on the manager only: `history`, `records`, `watch`, `db
  query`; the offline mode through `chibio-manager --offline`.
* Tests: `watch_next` across a datalogger restart (new incarnation:
  reload), a manager restart (new epoch: reload), a cursor older than
  the window (reload), an empty poll (answer before the deadline); the
  system state arriving as `System` items, and the datalogger down
  reported as `Datalogger {up: false}`; many
  web clients' long polls against the in-flight limit; offline mode
  refused while the stack runs.
* Done when: these tests, `chibio-web/tests` and the browser app pass; the
  browser app is checked by hand in the preview with the simulator
  stack.

**WP14 real-time priorities.** Opus. Phase B, after WP3, WP6 and WP13c.
Following the priorities report (`docs/measurements/process-priorities.md`
§8, branch `proposal-realtime-threads`): the supervisor, the HAL and the
reactors run real-time; the datalogger, the manager, the web and
`chibioctl` don't. None of the RT processes links tokio or SQLite (user,
2026-12-15). Rules (review of phase B, 2026-12-15):
* in the HAL, `hal-safety` at or above the watchdog and the executors;
  the HAL's `cq-dispatch` above every reactor thread;
* script threads may run RT, under a budget (user, 2026-12-15), as the
  priorities report describes in §6.7 ("`RLIMIT_RTTIME` for the script
  threads"; its device test in §6.8): the reactor sets `RLIMIT_RTTIME`
  (soft: the budget, e.g. 20 ms; hard: a backstop, e.g. 1 s, to be
  measured) and installs a
  `SIGXCPU` handler before any thread goes RT. On `SIGXCPU` the handler
  demotes the calling thread to `SCHED_OTHER`, resets the soft limit and
  sets a flag; another thread logs the demotion and counts it in the
  script's status. So a user script stuck in a loop runs as an ordinary
  thread after its budget and can't starve the non-RT processes. A
  demoted thread is promoted again not before about a minute after the
  demotion, and only at the end of a handler run, just before it blocks
  for its next event: the kernel resets the RT time counter only when
  the thread wakes as an RT thread, not on `sched_setscheduler`, so a
  promotion while it runs would fire `SIGXCPU` again at the next tick.
  The hard limit is there because the board has one CPU (user,
  2026-12-15): if a demotion fails, a thread spinning at RT priority
  would livelock the system. At the hard limit the kernel kills the
  reactor process; the supervisor restarts it (with its back-off), and
  the manager joins and resumes it from the last checkpoint. The kernel
  raises the soft limit by 1 s per `SIGXCPU`, but not past the hard
  limit, so the handler resets it every time;
* then the supervisor's monitoring, then the reactors' RT threads;
* the supervisor judges the non-RT children by their exit or a much
  longer health timeout (5.4, "Stuck detection");
* no priority inversion on the control path: RT processes wait only on RT
  processes there; every RT process logs through the non-blocking writer;
  the forced commits at `run` and `stop` wait on the datalogger, which is
  acceptable off the control path;
* the kernel's RT throttle (`sched_rt_runtime_us`) stays, so sshd and the
  way out stay alive.
* Tests: a script stuck in a loop is demoted after its budget, shows the
  demotion in its status, and is promoted again only after about a
  minute, at the end of a handler run; with the demotion disabled, a
  spinning script is killed at the hard limit and the reactor comes back
  through restart, join and resume; the non-RT processes keep running
  meanwhile.

**WP9b stack tests for phase B.**
* All T2 suites again.
* New lock-up cases:
  - `SIGSTOP` of the HAL with full buffers;
  - `SIGSTOP` of a reactor while the HAL replies to it (`EAGAIN`, closed
    connection, reconnect without a storm);
  - a reactor with a long `measure` in both workers while a stop arrives;
  - `SIGSTOP` of the manager and of the datalogger under RT load: not
    killed in a loop.

**WP11b deploy.** The manager and the datalogger in the deploy and
campaign scripts, as WP11a; the new unit file.

**WP10 docs.** Sonnet, checked by the coordinating session. Through both
phases:
* design.md, hal.md;
* DEVELOPMENT.md: new processes, `chibioctl cq-decode`, the subscription,
  `watch_next`, the offline mode;
* usermanual.md: configuration of the commit interval; half-created and
  half-ended experiments; `chibioctl db query`;
* FAULT-TEST-PLAN.md: new failure cases;
* openissues.md: the stale-on entry narrowed; the new entries from
  section 9.

### Validation on the device

Only with the user's OK for each step, following the
`deploy-and-run-on-device` skill.

* **V3** the simulator stack on the device for phase B: the device-sim set,
  CPU and latency against phase A, and the time and CPU of a `history`
  page and of `watch_next` with one browser.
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

phase B, after V2:
         ┌─► WP3 ───────────────────────────────────────┐
WP0b ────┼─► WP13a ─► WP6 ─┐                            ├─► WP14 ─► WP9b, WP11b ─► V3 ─► V4
         └─► WP12 ──► WP7 ─┴─► WP13b ─► WP13c ──────────┘

WP10 alongside both phases
```

## 12. Decisions

The user signed the design off on 2026-12-15, phase 0 included, with these
answers:

| # | Question | Decision |
|---|---|---|
| Q1 | A separate watchdog process? | No: the watchdog stays a thread in the HAL, unchanged, with no new gate condition |
| Q2 | The manager as its own process; `chibioctl --direct`? | Its own process, at first `chibio-rpc`; renamed `chibio-manager` (user, 2026-12-15, with the redesign of the joins). No `--direct` mode for now. Phase B adds an offline mode for the database only, through `chibio-manager --offline` (7.3) |
| Q3 | Supervisor health and reactor list through the datastore? | Yes, in both phases. The review revision of phase B had the manager poll the supervisor instead; the user restored Q3 on 2026-12-15: the supervisor publishes its system state to the datalogger, which keeps it in memory only and relays it to the manager; nobody polls (section 6) |
| Q4 | Codec | MessagePack with named fields |
| Q5 | Order of work | Phase A (transport, datastore, subscription) first, measured, then phase B |
| Q6 | Per-lease sequence number in the HAL | Yes, if it adds no new issues: see 12.1 |
| Q7 | One-day benchmark on the device (V0) | Yes, after the current experiment |
| — | The collector proposal in this branch | Copied as `docs/proposal-data-collector.md`; this document wins where they differ |

Also decided while discussing the design (user, 2026-12-15): the
manager is its own process (first called the RPC server, `chibio-rpc`;
renamed `chibio-manager`); a subscription is one `listen` command,
then a one-way stream; a slow web may show stale data; messages are capped
at 64 KiB without fragments; the script library is served as paths; no
thread is created to answer a command; the reactor's `api` lane may wait
for a compile at a join (rare, accepted); the request deadline stays;
scripts are copied into the experiment folder at creation and only their
hashes go into the database; `sysconfig` holds only system-wide settings,
`experiment_config` the per-experiment ones; script parsing moves into
its own crate `chibio-script`; the library's declarations come from the
manager's `scripts()` (parsed on every call), an experiment's from
`experiment_scripts()`, written into its database at creation (by the
manager after WP13); the datalogger handles only the data stream, the
manager all other database work and the experiment lifecycle, the
supervisor only processes (7.4).

**Scripts are never sent over the command queue, nor stored in the
database** (user, 2026-12-15). When an experiment is created (by the
supervisor in phase A, by the manager in phase B), its creator copies the whole script library into `<experiment>/scripts/` (paths
kept, files and directories synced) and records, in the new database and
in the same creation step, each copied file's path, SHA-256 and
declarations (`ScriptInfo`, or the load error). A reactor joins by naming
scripts by path in that copy; it reads the files there and checks each
against its hash (phase A: from the database, read-only; phase B: from the
`join` message, 7.4). Only a join fails hard on a missing or altered
file, at a first start as at a resume (the copy might be truncated): the
join is refused, the reactor stays idle and shows the error in its
status. Readers that hand out a script's text (the export, the web's
script view) never fail because of it: they put a warning comment line on
top of a file whose hash differs and a placeholder for a missing one. The
run configuration (`ForcedCommit.run_config`, `Loaded.run_config`) holds
names, paths and hashes; `ScriptSource::Inline` is gone, and `chibioctl`
names library paths. Scripts added to the library later are not available
to a running experiment. The hash is for paranoia: it should never
mismatch.

**Decided for phase B** (user, 2026-12-15, with the review of phase B,
13.2, and the redesign of the joins after it): a supervisor death
power-cycles the reactors (B1); the RPC server is renamed the manager,
`chibio-manager`; the supervisor knows nothing about experiments: it
starts a reactor process for every present device and sends the manager
one-way presence notices (device, present or gone; no process number),
retried about once a second and coalesced; at its start the manager
pings the supervisor, which re-sends every reactor's presence once; the
manager asks each reactor its state and joins, resumes, stops or leaves
it alone accordingly, so repeated notices are harmless; the reactor has
the states `idle`, `loaded` and `running`, with `join`, `resume`
(several chunks, each below 64 KiB), `run` and `stop`, sent by the
manager directly, each carrying the experiment and a join generation;
the resume state is the newest checkpoint and the highest stored `seq`,
read by the manager after a `flush` of the datalogger; a crash loses
what happened since the last checkpoint; a crashed reactor stays idle
until the manager rejoins it, and a badly broken manager resumes
nothing (accepted); a join may name a device not yet present;
half-created and half-ended experiments are shown to the user with a
clean-up action, never repaired automatically; leave and end are a
`stop` from the manager; the datalogger runs no queries, so its `open`
goes; the web stays its own systemd unit; script threads may run
real-time under the `RLIMIT_RTTIME` budget (WP14) (B2, 7.4).

**Phase B tables signed off** (user, 2026-12-15): the tables of WP0b in
`docs/rpc-methods.md`, with the open points decided as listed there.
Among them: single values are small (at most `MAX_VALUE_BYTES`, refused
where set), so resume chunks split only between values; the system state
goes through the datalogger again, without polling (Q3).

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
* **It closes the gap the deadline leaves, for switch-ons.** A stale on
  arriving after a newer request is refused, and the newer request
  stands. That is also the reactor's latest intent.

**A switch-off is never refused as stale** (review of phase B,
2026-12-15). `set_outputs` with all levels 0, `run_pump` with duration 0,
`stop_pumps` and `release` are applied whatever their number, and don't
lower the highest number applied. A stale off arriving after a newer on
therefore still switches off, as without the number: the safe direction.
It needs a caller that gave up on the off (5.4), and the output stays off
until the reactor's next request for it. Refusing an off on a number is
never worth the risk that the number is wrong.

**The rule it depends on:** all output requests on one lease come from
senders that are serialised, as the adapters are. `chibio-hal-client` and
`chibioctl` hold leases of their own; theirs reach the HAL through the
manager's forwarding, whose ordinary and urgent connections are not
ordered against each other (7.1). WP3 checks every holder of a lease,
the manager's forwarding included, against this rule. If it finds one
that isn't serialised, the number is left out for it and the user is
told.

## 13. Review

An independent review (2026-12-15) read the draft, this proposal and the
code. Its verdict on the first version: the transport choice is sound
(SEQPACKET, non-blocking sends, a connection per thread, absolute
deadlines), but it wasn't ready for sign-off.

### 13.1 The first review: what it found, and what changed

| # | Finding | Change |
|---|---|---|
| B1 | A 2-thread worker pool could delay switch-offs behind long calls; several HAL safety calls had no class | lanes cut along the existing locks (`measure` on its own lane, the stops on the lifecycle lane); no threads per request (the user); a first classification of every method; `all_off`, `all_off_everywhere`, `release` and `force_release` as `Deferred` with a join counter (5.4) |
| B2 | The dispatcher's heartbeat in the watchdog gate was a new way to cut power, against the user's instruction of 2026-12-11 | removed (section 4, 5.4) |
| B3 | A switch-off could be lost: while a new connection waits for the hello's answer, or when a closing connection's queued requests are dropped | hello sent back to back with the first request; `safety` calls connect within their own deadline; drain before close; tests (5.2–5.4, WP1, WP3) |
| B4 | 512 KiB datagrams need large contiguous kernel memory | 64 KiB messages, no fragments (the user: "plenty"); `experiment_state` read from the database; `ENOBUFS` means not delivered (5.1) |
| B5 | `Inline` handlers weren't lock-free: reactor `status` waits for `host.inner` across compiles | strict rules; `status`, `script_state` and `validate_config` are on the `api` lane; WP0 lists every `Inline` handler's locks (5.4) |
| I1 | The stale-on fix was claimed too broadly | narrowed; the per-lease sequence number is Q6 (5.4) |
| I2 | The tarpc leg rebuilds fresh deadlines in the manager | the absolute deadline is carried over tarpc too (5.2, 5.6) |
| I3 | `thread_local::ThreadLocal` neither closes connections at thread exit nor protects a reused thread id | `std::thread_local!`, stale replies discarded, `SOCK_CLOEXEC` (5.1, 5.3) |
| I4 | `EAGAIN` on a call connection practically can't happen; the "not delivered" benefit was oversold | corrected; buffers sized per link (5.1, 5.3) |
| I5 | Responder and fd lifetime | `Arc<Conn>` with `OwnedFd`, removed from `epoll` at shutdown (5.4) |
| I6 | The completion form's details: re-routing, the `Clock`, `wait_events` expiry | written out; expiry on `hal-safety` (5.5) |
| I7 | Pushing the backlog at subscription start can livelock; no `committed` item; no history without a live thread | the backlog stays in the stream: the user wants one `listen` command and no back and forth. A closed connection still makes progress, and the backlog is small; a short `listen` serves one-off reads. New items; committer rule (6.1) |
| I8 | Dispatcher priority not addressed | two listeners and dispatchers; priorities stated (section 4, 5.4) |
| I9 | The 37× factor doesn't carry over; phase A's success test was wrong | measurement caveats; the V0 device spike; success criteria per phase (section 3, 11) |
| I10 | Plan gaps: the manager isn't mechanical, sizing too low, deploy and budget missing, coordination with the priorities work, missing tests | Opus for WP7; the macro generates the wire layer only; new estimates; WP11 deploy; WP0 coordination; the missing tests in WP1, WP3, WP7, WP9 |
| minor | The protocol hash is redundant; per-reactor manager sockets need the reactor list; `locate.script_dirs` duplicates `library`; NaN in JSON; `MSG_NOSIGNAL` and errno handling | each taken (5.1, 5.2, 5.6, 7.1) |

### Suggestions taken over unchanged

* The review's answers to Q1 (no watchdog process), Q3 (yes), Q4
  (MessagePack) and Q5: reverse the order, so the polling goes first.

### Not taken

* None of the findings was rejected.
* One alternative from the review isn't taken: turning on serde_json's
  `float_roundtrip` and keeping JSON would give much of the codec's
  benefit. The draft asks for a binary format, so MessagePack stays.

### 13.2 Review of phase B

A second review (2026-12-15) read 7.4 and the plan for phase B. The user
decided its two blocking findings; the rest were applied as fixes.

| # | Finding | Change |
|---|---|---|
| B1 | A supervisor death stops the HAL, so it power-cycles every reactor | accepted and signed off by the user (7.4) |
| B2 | Joins through the supervisor make the manager necessary to start or resume experiments | accepted by the user, and the joins redesigned after the review: the manager joins and resumes the reactors directly, from the newest checkpoint and the highest stored `seq` (which settles the review's later points: no stale checkpoint from a replayed join, no `seq` collisions; a script deactivated after the last checkpoint is active again after a crash, as anything since the last checkpoint is lost); the supervisor holds no experiment state and only reports reactor presence; late devices; half-created and half-ended experiments shown with a clean-up action (7.4) |
| I1 | The supervisor called the manager ("continue the experiment") | removed; the supervisor only sends one-way presence notices, retried while the manager is down, and never waits; the manager pings at its start for a re-send (7.4) |
| I2 | Joins could overtake each other, and waited behind other calls | one lifecycle sequence per device at a time in the manager, each message answered before the next; every message carries the experiment and a join generation, and the reactor refuses one that doesn't match (7.4) |
| I3 | Priorities could starve the HAL's safety thread or kill starved non-RT children in a loop | `hal-safety` and the HAL's dispatcher placed; script threads RT only under the `RLIMIT_RTTIME` budget, demoted on `SIGXCPU` at the soft limit, the reactor killed and resumed at the hard limit (user, 2026-12-15, in place of "script threads never RT"); non-RT children judged by exit or a long timeout (5.4, WP14) |
| I4 | A switch-off could be refused as stale; the manager's forwarding wasn't in the lease-holder check | switch-offs never refused; the check includes the forwarding (12.1, WP3) |
| I5 | `KillMode=control-group` signals every child at once; the datalogger's 2 s bound was too short; a forced commit to a stopping datalogger could hang | `KillMode=mixed` with an ordered stop; 30 s bound, a shutdown writer, the final checkpoint batch as the reactor's last message, forced commits refused while draining (7.4) |
| I6 | The `watch_next` cursor couldn't detect a manager restart or a cursor outside the window | cursor with item counter, epoch and incarnation; `reload`; `max_wait` below the deadline; long polls count against the limits (7.4) |
| I7 | The plan didn't match 7.4 | WP0b; WP13 split into WP13a–c with tests; WP6 and WP7 without adoption; new order (section 11) |
| I8 | `history` unbounded; `chibioctl` lost its offline use | paged `history`, measured in V3; offline mode through `chibio-manager --offline` (7.3) |
| minor | the web's unit, `query`'s threads and its effect on the datalogger, the exit checkpoint, the WAL `TRUNCATE`, `publish_system`, a HAL ignoring EOF, pipe details | the web stays its own unit (user, 2026-12-15; 7.2); section 6 and 7.4; `PASSIVE` exit checkpoint; `TRUNCATE` in the manager's end; health from the supervisor directly (Q3; reversed by the user at the tables' sign-off, 2026-12-15: system state through the datalogger, no polling, section 6); bounded by the stop timeout; `pipe2`, fd 3, a watcher thread (7.4) |
