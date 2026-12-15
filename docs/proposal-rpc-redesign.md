# Proposal: a command queue between the stack's processes

Status: proposal for discussion, 2026-12-15. It works out the user's
draft (`docs/rpc-redesign.txt`) and gives an implementation plan. It isn't
implemented. It changes shared contracts (`chibio-api`, `chibio-rpc`,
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
  answers it at once, queues it on the executor that will answer it, or
  hands it to a small worker pool. Any thread can send the reply when it is
  ready. Nothing ever blocks in the dispatcher.
* **Sends never block.** A full socket buffer (`EAGAIN`) is an error. On a
  request it means "the receiver is stuck or overloaded"; the caller gets
  `Unavailable` and knows the request was **not** delivered. On a reply the
  server closes the connection. The buffers are sized so that this never
  happens in normal operation.
* **Callers use one connection per thread.** It is made lazily and is local
  to the thread, so threads need no lock and no receiver thread. A call is
  `send`, then `poll` and `recv` on the caller's own thread until the
  deadline. The reactor's script threads get their own HAL connection
  without any code noticing.
* **A new process, the datastore** (`chibio-datastore`, the collector of
  the collector proposal), receives the reactors' records and state as
  one-way messages, commits them to SQLite and serves a live
  **subscription**: it pushes everything new to every subscriber. A
  subscriber that can't keep up is disconnected and catches up from the
  database.
* **Outside the stack** (`chibio-web`, `chibioctl`, tools) everything goes
  through a **gateway** process (`chibio-gateway`). It serves today's
  tarpc + JSON services and forwards each call over the command queue. It
  doesn't relay data. It tells clients where the databases, the scripts and
  the datastore's subscription socket are.
* **The web** reads history from the database itself, read-only, and
  subscribes to the datastore for live data with one thread per web
  process. That thread starts with the first browser and stops after the
  last. The web no longer polls the reactors.
* **One declaration per service.** The `chibio-api` traits stay the
  interface. One macro in `chibio-rpc` generates from a single method list:
  the command-queue client and server, the tarpc service, and the
  gateway's forwarding. Each implements or calls the same trait.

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

All of these run on the development host, an x86 desktop. The device is
about 35× slower for this kind of work: 43 µs against 1.6 ms for the
empty tarpc call.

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
   control message takes about 2 µs on the host in any format, roughly
   70 µs on the device. That is a few percent of today's 1.6 ms round
   trip; the rest is hand-offs. For bulk data, decoding dominates and the
   format changes it by 10–20 %. Not sending the data at all saves 100 %:
   deltas instead of snapshots, and the web reading the database directly.
3. **JSON loses float precision today.** In a test of 100 000 floats,
   12 % came back different in the last bit, because serde_json's
   `float_roundtrip` feature is off. MessagePack carries floats as 8 raw
   bytes and is exact.

**Socket limits.** With the default send buffer (212 992 B on the host
and, by kernel default, on the device):
* 26 messages of 4 KiB were queued before `EAGAIN`. A send never wrote
  part of a message.
* A 300 KB message failed at once with `EMSGSIZE`.
* The `net.unix.max_dgram_qlen` limit (10 messages) didn't apply to a
  connected pair, since 26 were queued.

## 4. Processes and links

```
                       ┌───────────── outside the stack ──────────────┐
   browser ── HTTP ──► chibio-web ─── tarpc/JSON ──►┐      chibioctl ─┤
                         │   │                      │                 │
          read-only      │   └─ subscription (cq) ─►│◄── tarpc/JSON ──┘
          SQLite ◄───────┘                          ▼
                                             chibio-gateway
   ─────────────────────────── command queue (cq) ───────────────────────────
     chibio-supervisor ◄──────────► chibio-hal ◄───── chibio-reactor ×N
          │   ▲                                       │  ▲
          │   └──────── time_status ──────────────────┤  │ commands (via gateway)
          ▼                                           ▼
     chibio-datastore ◄── records, state (one-way) ───┘
          │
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
| gateway | all four | cq | forwarding the calls of outside clients |
| web | gateway | tarpc/JSON | commands, supervisor calls, `locate` |
| web | datastore | cq subscription | live records and state |
| web | databases | SQLite, read-only | history, records |
| chibioctl | gateway | tarpc/JSON | all commands |

**The watchdog.** The draft says "the watchdog also communicates with the
HAL". Today there is no watchdog process. The watchdog is the
`hal-watchdog` thread inside the HAL. It toggles the pin only while its
gate holds: no stuck executor, no bus fault, no controlled power cycle
(hal.md, "Watchdog"). This proposal keeps that and adds the dispatcher's
heartbeat to the gate (5.4). A separate watchdog process is open question
Q1 (section 12).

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

**Buffer sizes.** Every cq socket sets `SO_SNDBUF` with `SO_SNDBUFFORCE`
(the stack runs as root, so no sysctl changes) to `CQ_SNDBUF` = 1 MiB.
`MAX_MESSAGE` = 512 KiB:
* A larger request is refused by the sender with `TooLarge`.
* A larger reply is replaced by a `TooLarge` error reply.

The largest messages today:
* `join(config)` with inline sources: the seven standard scripts together
  are 67 KB;
* `library`;
* `experiment_state`.

History and record pages no longer cross the queue (section 7). On a host
without root (tests), `SO_SNDBUF` is capped by `wmem_max`, which is 4 MiB
on the development host.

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
  processes on one machine, so an absolute deadline needs no conversion
  and nothing can make it fresh again.
* **The status byte** of the reply. It separates the server's domain
  answer from a refusal by the queue itself, with no extra envelope in
  the body.

**Hello.** The first message on a connection, sent by the client. It
carries:
* the service name,
* the build version,
* a `protocol` hash: a hash of the service's method list and of the
  versions in its argument and result types, generated by the macro;
* the client's name (`reactor-<id>/adapters`, …, for logs).

The server answers with its own build version and an `instance_id`,
random per process start. On a mismatch the server closes the connection
and logs it.

All binaries are built from one commit (design.md §3.6). The hello only
turns a deployment mistake into a clear error instead of garbled
decoding. A changed `instance_id` on reconnect tells the client the server
restarted. Today `wait_events` does this on its own; with the hello every
client can.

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
uses it, made at that thread's first call: `ThreadLocal<Conn>`, from the
`thread_local` crate.

A call:
1. encodes the request;
2. `send(MSG_DONTWAIT)`;
3. `poll`s its own connection until the deadline (plus 250 ms grace, as
   today);
4. `recv`s and checks the request id;
5. decodes.

There is no lock, no receiver thread and no hand-off. A thread has at
most one call outstanding, so a reply never belongs to another caller.
`Arc<dyn Reactor>` stays shareable, so the coordinator, adapters, script
and measure code don't change. The lock-free connection per script thread
that the draft considers comes with it.

| Event | Result for the caller |
|---|---|
| `EAGAIN` on send | `Unavailable("busy")`. **Not delivered** (new: today a refused request and a lost one look the same). The connection stays |
| `EMSGSIZE`, larger than `MAX_MESSAGE` | `TooLarge`, not delivered |
| no reply by deadline + grace | `Timeout`. Outcome unknown; the connection is closed, so a late reply can't be taken for the next call's |
| EOF, `ECONNRESET` | `Unavailable`. Outcome unknown; reconnect at the next call |
| reply status 2 | `Timeout` (expired), `Unavailable` (busy, shutting down) or `Internal` (unknown command, protocol error), as today |
| connect fails | `Unavailable` (`Timeout` if the 1 s connect time runs out) |

There are no retries, as today (design.md §3.5).

**A multiplexed connection** (`CqMux`), for the two clients that need many
calls in flight:
* The gateway, on tokio: `AsyncFd` around the socket, and a map from
  request id to waiter.
* The datastore subscription in the web, which reads stream items.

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

**The dispatcher.** One thread per serving process (`cq-dispatch`). It
runs `epoll` over the listening socket and all connections. Per
connection it reads at most 16 messages per wake-up, round-robin, so one
busy client can't starve the others. It checks the header and the hello,
then dispatches by the method's **class**. The class is declared once
with the method (5.6) and replaces today's `Run`:

| Class | The dispatcher | Who replies | Examples |
|---|---|---|---|
| `Inline` | runs the handler itself; it must not block or wait for a lock held across I/O | the dispatcher | HAL `info`, `health`, `devices`, `acquire` (state mutex only); reactor `ping`, `status`, `variables`; supervisor `time_status` |
| `Deferred` | validates, queues a job with a `Responder` | whoever finishes the job: the executor, the event hub, the safety thread | HAL `set_outputs`, `run_pump`, `pulse`, `renew`, `release`, `stop_pumps`, `read_temperatures`, `measure_spectrum`, `wait_events`, `all_off` |
| `Worker` | hands the request to the process's worker pool (`cq-worker-N`, 2 by default) | the worker | reactor `join`, `measure`, `activate_script`, `deactivate_*`, `join_experiment`, `leave_experiment`; supervisor `create_experiment`, `end_experiment`, `export_csv`; HAL `scan`, `reset_fault`, `reprobe_slot`, the fault and sim calls |
| `OneWay` | runs the handler; there is no reply | — | datastore `append`, `publish` |

**Deadlines.** The dispatcher drops a request whose deadline has passed
before dispatching it, unless the method is an always-run method (below);
it sends `refused: expired`. A `Deferred` job carries the deadline, and
the executor checks it when the job starts (`device_op_until`, unchanged).
A job whose caller timed out is skipped there, as today.

**The rule of design.md §3.2 stays**: a switch-on never runs after its
deadline; a switch-off is never dropped. Every method still declares
`mutate`, `always` or `safety`:
* `safety` and `always` requests are never expired by the dispatcher.
* `safety` jobs go to the front of the executor queue, as today
  (`pass_now`, `submit_all_off`).

The safety threads (`chibio-rpc-safety`, up to 64) go away: they existed
because a blocking-pool thread could be parked behind a stuck executor.
The dispatcher never waits, so a switch-off is queued as soon as it is
read.

**Order.** The dispatcher handles one connection's requests in the order
they were sent, and queues `Deferred` jobs on the executor in that order.
Together with the absolute deadline this **fixes the open issue** "A stale
'on' can still overtake a newer 'off' inside the HAL RPC server" for
requests on one connection. Requests from different threads were never
ordered, today or here; the adapters serialise their own calls through the
`StepLock`.

**Replies from other threads.** `Responder` holds the connection (an `Arc`
of the fd) and the request id. `respond(result)` encodes and sends with
`MSG_DONTWAIT`. On `EAGAIN` it shuts the connection down: the client sees
EOF, its outstanding calls fail as "outcome unknown", and it reconnects. A
`Responder` dropped without an answer sends `Unavailable` (today's
`OneShot` semantics). A reply to a connection that has closed is dropped.

**Stuck detection.** The dispatcher bumps a heartbeat on every loop. The
HAL's watchdog gate adds "dispatcher heartbeat older than 2 s" to its
conditions. A HAL that can no longer read requests then stops toggling,
exactly like a stuck executor. In the reactor and the supervisor, the
supervisor's `ping` already covers this (it is `Inline`).

**Start-up and shutdown** stay as they are: bind only once ready (the HAL
after `HalCore::start`). On SIGTERM: stop accepting, `shutdown()` every
connection, then the process's own shutdown (HAL: all-off, watchdog low).
`Worker` and `Deferred` replies after that are dropped.

### 5.5 What the HAL core needs

`HalCore` today answers each operation on the calling thread: it queues a
job and waits for its `OneShot`. The dispatcher must not wait, so the hot
operations get a completion form:

```rust
fn set_outputs_then(&self, dev, lease, levels, ttl, deadline: Option<MonoTime>,
                    done: impl FnOnce(HalResult<()>) + Send + 'static);
```

`device_op_until` already builds a job and a reply. The completion form
passes `done` as the reply. The synchronous trait methods become "call
`_then`, wait for `done`", so the in-process users are unchanged (tests,
`chibioctl script test`, `chibio-hal-diag`). Ops that aren't converted run
in the `Worker` class.

`wait_events` registers its `Responder` with the `EventHub` instead of
parking a thread. `notify` answers every registered waiter whose
`after_seq` is now covered. A timer wheel on the dispatcher (its `epoll`
timeout) answers the ones whose `max_wait` ran out.

The thread-local request deadline (`chibio_clock::request_deadline`) is
replaced by the explicit `deadline` argument on these paths. Code that
reads it today (`device_op`) gets the argument instead.

### 5.6 One declaration, two transports

Today the services are listed three times by hand: in `service.rs` (tarpc
traits), `client.rs` (deadline groups) and `server.rs` (run classes). They
become one table per service, given to a `macro_rules!` macro in
`chibio-rpc`:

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

It generates:
* `cq::HalClient`: implements the `chibio-api` traits (`Controller`,
  `Reactor` through `.device(id)`, `HalAdmin`) over the command queue;
* `cq::serve_hal(impl HalServerOps)`: the dispatch table, with the classes;
* the tarpc service and its server over **any** implementation of the
  trait. The gateway passes a `cq::HalClient`, which is all of its
  forwarding;
* the async tarpc client for the web and `chibioctl`;
* the `protocol` hash for the hello.

So every component is still written against the `chibio-api` traits: the
in-process `HalCore`, the cq client, the tarpc client and the fakes in
tests are interchangeable, as design.md §2.2 says today. A method added to
a trait is added in one table.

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
| `open(device, folder) -> Loaded` | `Worker` | request |
| `commit(device, folder, records, checkpoint, run_config?)` | `Worker` | request: the forced points |
| `subscribe(SubscribeRequest) -> SubscribeStart`, then stream items | `Inline` | subscription (6.1) |
| `health`, `open_experiment`, `close_experiment` | `Inline` / `Worker` | from the supervisor |

The datastore runs no queries (collector proposal §3.1). Its threads are
the dispatcher, a worker (for `open` and `commit`) and the committer, which
commits every `commit_interval`, 60 s by default.

### 6.1 The board and its subscriptions

The draft's "board" is the datastore's memory:
* per device, the uncommitted records;
* a **window** of committed records, kept for at least two commit
  intervals;
* the newest state (variables, status, script states).

**`subscribe`.** A client (the web's live thread, `chibioctl watch`) sends:
* `subscribe {devices: all | [..], after: {device: seq}, state: bool}`.

The reply:
* `SubscribeStart {incarnation, per device: {first_seq_held, last_seq,
  committed_seq}, state snapshot if asked}`;
* then the records with `seq > after` that the board holds.

After that the datastore sends a **stream item** for every new record
batch and every state change. Each item carries the device, the seq range
or state version, and the body.

* **Too slow.** On `EAGAIN` the datastore closes the subscription, as the
  draft says. The client reconnects and subscribes again with its last
  `seq` per device.
* **The window moved past it.** If `after` is below `first_seq_held`, the
  reply says so per device. The client then reads the records from the
  database up to `committed_seq` (they are committed: the window covers
  more than two commits) and subscribes again from there.
* **A new incarnation** (the datastore restarted) means: reload from the
  database. The uncommitted records of the old incarnation are lost and
  marked as a gap.
* **Item size.** A device's batch is bounded by its records per commit
  interval, about 25 per minute. An item larger than `MAX_MESSAGE` is
  split.

Sending the stream costs the datastore one encode per item. The same bytes
go to every subscriber; with one web process that is one.

### 6.2 What it replaces

These go away:
* in the reactor: the tail, its SQLite connection and the history, records
  and updates calls (collector proposal §4);
* in the supervisor: the history relay;
* in the web: the per-second `status`, `variables` and `variable_updates`
  on every reactor.

## 7. Outside clients: the gateway and the web

### 7.1 `chibio-gateway`

A small process that serves `hal.json.sock`, `reactor-<id>.json.sock` and
`control.json.sock`: today's tarpc services, generated (5.6), on its own
tokio runtime. Every call is forwarded over a `CqMux` to the process that
serves it, with the caller's deadline. It holds no state except the
connections.

It adds one service, `Locate`:
* `locate() -> {data_root, current_experiment: {folder, database path},
  script_dirs, datastore_socket, reactors: [{device, socket}]}`.

That is how the draft's "information about where the database is located,
and similarly for scripts" reaches clients.

* **Datastore calls.** The gateway doesn't forward reads to the datastore,
  as the draft says. Clients subscribe to it directly (the socket is in
  `locate`) and read the database themselves.
* **Where it runs.** It is started and adopted by the supervisor, like the
  HAL. A gateway that is down only cuts off the outside: the stack runs
  on.
* **Load limits.** It runs in the web's scheduling class (priorities
  report layer 1: nice, autogroup), so outside load is held back before
  it reaches the stack. Today's limits move from the web into the gateway:
  - at most 30 requests in flight per target;
  - the urgent lane for switch-off calls, now chosen by the method's class
    `safety` rather than by hand.

  A burst of outside calls therefore never fills a cq buffer. The web keeps
  only its HTTP-level timeouts.
* **The urgent lane.** Switch-off calls bypass the gateway's limits. On
  the cq side they use their own connection per target, so they never wait
  behind a full ordinary connection.

### 7.2 The web

* **Commands** (set a variable, manual control, activate, measure, join,
  experiments, time) go to the gateway as today. The tarpc client is
  generated, and the routes are unchanged.
* **History and records**: read-only from the databases, through
  `chibio-store-read`, the reader rules of design.md §7.11, and the
  collector proposal §3.6:
  - the merge with uncommitted records is a library function;
  - the uncommitted records come from the subscription's start.
* **The live thread.** It is created when the first SSE client connects,
  and ends 30 s after the last one leaves (so a page reload doesn't restart
  it). It is a plain thread with a blocking `CqMux`:
  - it subscribes to the datastore;
  - it turns the stream into today's SSE events (`reactor`, `vars`,
    `values`, `updates`, `gone`), once for all browsers;
  - it hands them to the tokio broadcast that exists today.

  The per-second poller (`stream.rs`) goes. The supervisor's `health` and
  the reactor list stay a poll through the gateway, every 2 s, or come
  through the board (Q3).
* **Manual sessions.** The keep-alive every 3 s goes through the gateway's
  urgent lane, as today.

### 7.3 `chibioctl`

`chibioctl` talks to the gateway; its commands are unchanged. Two
exceptions:
* `chibioctl history`, `records` and `updates` read the database (with
  `--data-dir`, as `export` does) plus the subscription.
* `chibioctl watch` (new) prints the subscription.

When the gateway is down, `chibioctl --direct` uses the cq clients
directly. That is for diagnosis on the device, as `chibio-hal-client` is
today. See Q2.

## 8. Threads, before and after

| Process | Today | After |
|---|---|---|
| HAL | 2 tokio workers, blocking pool (one thread per request in progress), up to 64 safety threads, executors, hal-safety, hal-maint, hal-watchdog | `cq-dispatch`, 2 `cq-worker`, executors, hal-safety, hal-maint, hal-watchdog |
| reactor | 2 tokio workers, helper runtime, blocking pool, `api-hal` per lifecycle call, coordinator, adapters, scripts, measure, script-completions, shutdown | `cq-dispatch`, 2 `cq-worker`, coordinator, adapters, scripts, measure, script-completions, `ds-send` (records and state to the datastore), shutdown |
| supervisor | 2 tokio workers, helper, blocking pool, sup-* | `cq-dispatch`, 2 `cq-worker`, sup-* |
| datastore | — | `cq-dispatch`, `cq-worker`, committer |
| gateway | — | tokio (2 workers) |
| web | tokio | tokio, live thread |

There is no tokio left in the HAL, the reactors, the supervisor or the
datastore. The reactor keeps `tokio::signal` only for SIGTERM; a
`signal-hook` thread or a `signalfd` in the dispatcher replaces it.

## 9. What this design does worse than today

1. **We own the protocol.** tarpc gave us framing, request ids, deadlines,
   concurrency limits, cancellation and reconnects, tested by others. Now
   it is our code, and every corner needs our own tests: partial reads,
   replies after close, `EAGAIN` on each side, hello mismatches,
   reconnects, fairness. Estimated new code: about 1500 lines for
   `chibio-cq` and the macro. `chibio-rpc` today is 1800 lines, most of
   which (the tarpc glue) goes or becomes generated.
2. **Two RPC systems.** The command queue inside, tarpc outside, joined by
   the macro. A change to a service is still one table, but there are two
   transports to understand, debug and test. Each `chibio-api` type is
   encoded in two formats, which the round-trip tests must cover.
3. **`EAGAIN` closes connections.** Today a stalled server (`SIGSTOP`, CPU
   starvation, a long fsync) builds up a queue that drains later. Here:
   - a full send buffer refuses the caller's request at once;
   - a slow client loses its connection on a full reply buffer.

   With 1 MiB buffers and small messages this needs thousands of queued
   requests, so it really means "stuck". But it turns overload into
   `Unavailable` errors sooner, and every closed connection makes the
   outcome of its pending calls unknown. The lock-up tests (testkit
   `lockups.rs`) must show it doesn't cause storms of reconnects or
   failed script actions.
4. **One dispatcher per process is a single point of slowness.** An
   `Inline` handler that blocks (a lock held across I/O, an allocation
   storm) stalls every connection of that process. Today the blocking pool
   isolates handlers from each other. Mitigations:
   - the class of each method is reviewed;
   - `Inline` handlers may only take leaf locks;
   - the dispatcher's heartbeat is in the watchdog gate (HAL) and the
     liveness ping (others);
   - a debug build asserts that an `Inline` handler took less than 5 ms.
5. **More processes.** The datastore and the gateway are two more processes
   to supervise, adopt and restart: about 3–5 MB RSS each on a 483 MB
   board, and two more crash scenarios. The datastore is a single point of
   data loss: up to one commit interval of all reactors (collector proposal
   §6.2, accepted by the user).
6. **An extra hop for the web's commands:** web → gateway → reactor.
   Estimated +0.5–1 ms on the device; invisible next to HTTP.
7. **Message size limit.** A payload above 512 KiB fails, where tarpc
   accepted anything. Nothing on the queue comes close today, but large
   new payloads must be split or go through the database.
8. **Captures are binary.** Reading them needs `chibioctl cq-decode`
   (MessagePack to JSON).
9. **Thread-local connections** depend on the threads that use them. A
   thread that ends closes its connection. A process with many short-lived
   threads reconnects often: this is why `api-hal` becomes a pool.
10. **The web reads SQLite.** Its reads must follow the reader rules, or a
    read transaction left open grows the WAL. This is collector proposal
    §3.6, not new here, but now the web carries that risk.

What it avoids from today:
* tokio and JSON on the control path;
* thread hand-offs: from three or four per side to at most one, the
  dispatcher to the executor;
* the stale-on issue;
* deadlines that come back fresh;
* the safety-thread cap;
* the in-flight limit of 32 per connection;
* the per-second polling of every reactor;
* the history load inside the control processes.

## 10. Complexity

| Aspect | Today | After | |
|---|---|---|---|
| Transport code we own | glue around tarpc (~1800 lines, three hand-kept method lists) | `chibio-cq` (~1500) plus the macro (~400), one method list | about the same size; more of it is real logic |
| Third-party RPC | tarpc (pinned pre-1.0), tokio-serde, tokio in every process | tarpc and tokio in the gateway and web only; `rmp-serde`, `thread_local` | fewer moving parts on the control path |
| Threads in the HAL per request | 1 (blocking or safety) + 2 tokio hops | 0 | simpler |
| Ways a request can be in flight | tokio task, blocking-pool thread, safety thread, executor queue | executor queue or worker | simpler |
| Processes | supervisor, HAL, N reactors, web | + datastore, + gateway | more |
| Data paths | reactor ⇄ SQLite, reactor → web via polling | reactor → datastore → SQLite → web, datastore → web | different, not simpler: the collector proposal's trade-off |
| Failure cases to test | today's | + `EAGAIN` closes, + datastore down, + gateway down, + hello mismatch, + seq gaps | more |

**Overall:** the code is about the same size. Runtime behaviour is
simpler: fewer threads, one place per process where requests enter, no
hidden async. The system as a whole is somewhat more complex: two more
processes, two transports, a subscription protocol.

The datastore and the gateway are independent of the command queue. The
command queue alone (sections 5 and 8, without 6 and 7) is a smaller step:
- the HAL, reactors and supervisor switch to cq;
- a gateway serves the web and `chibioctl` as today;
- the web keeps polling the reactors, through the gateway.

The plan below takes that step first (phase A), so it can be measured
before the datastore lands (phase B).

## 11. Implementation plan

Branches:
* `proposal-rpc-redesign` is the integration branch for this work.
* Each work package runs on its own branch from it (`rpc-wp-<n>-<topic>`),
  in its own worktree, done by a subagent.
* The coordinating session reviews each package and merges it into
  `proposal-rpc-redesign`.
* Nothing is pushed or merged into `master` without the user.

Models:
* **Opus** for the packages with concurrency or safety logic: WP1, WP3,
  WP4, WP5.
* **Sonnet** for the mechanical ones: WP7, WP8, WP10, and the porting of
  tests in WP9.

### Phase 0: contracts (needs the user's sign-off)

**WP0 contracts and docs.** Sequential; the coordinating session does it.
* `chibio-api`:
  - `ReactorControl` without `history`, `variable_updates`, `records` and
    `library`;
  - `ControlService` without `experiment_history`, with `library`;
  - the new `DatastoreService` (ingest, subscribe, admin) and `Locate`;
  - `Record.seq` with gaps, and the `records_lost` event.
* The method tables (5.6) with command ids, classes and deadline groups.
* design.md §2, §3 (rewritten: transport, classes, deadlines, errors),
  §7.6–7.8, §7.11, §9; hal.md "Interface" (deadlines over cq, the
  completion form).
* Bring the collector proposal into this branch.
* Done when: the docs are reviewed and the user signs off.

### Phase A: the command queue

**WP1 `chibio-cq` crate.** Opus.
* Contents:
  - the SEQPACKET bind and connect;
  - the header, hello and protocol hash;
  - `CqClient` with thread-local connections, and `CqMux` (blocking and
    `AsyncFd`);
  - the dispatcher with its classes, round-robin fairness, the
    heartbeat, a timer wheel for deferred timeouts, and shutdown;
  - `Responder`;
  - the error mapping.
* Tests over real sockets:
  - round trips;
  - `EAGAIN` on request (not delivered, connection kept);
  - `EAGAIN` on reply (connection closed, waiters see `Unavailable`);
  - an expired request is not dispatched;
  - safety calls are never dropped;
  - order per connection;
  - fairness under one flooding client;
  - oversize messages;
  - hello mismatch;
  - peer death;
  - reconnect after a server restart (new `instance_id`);
  - `SO_SNDBUFFORCE` without root (falls back to capped `SO_SNDBUF`, with
    a warning);
  - more than 10 queued messages on a connected pair (`max_dgram_qlen`
    doesn't apply);
  - many threads with their own connections.
* The latency benchmark (port of `chibio-rpc/tests/latency.rs`).
* Done when: all of these pass on the host; clippy is clean.

**WP2 the service macro.** Opus. After WP1.
* `chibio_service!` generates the cq client and server, the tarpc service,
  the async client, the gateway forwarding and the protocol hash, from the
  three tables.
* Port `chibio-rpc/tests/roundtrip.rs` to run every method over cq, over
  tarpc, and over tarpc → gateway → cq, with the fake implementations of
  `tests/common`.
* `rmp-serde` round trip of every fixture type, including the float
  exactness.
* Done when: all fixtures round-trip on all three paths.

**WP3 HAL on cq.** Opus. After WP2.
* `HalCore`: the completion forms (5.5) of the `Deferred` operations, and
  `wait_events` with `Responder`s in the `EventHub`. The synchronous trait
  methods are rebuilt on top.
* `chibio-hal`: `serve_hal` over cq; the dispatcher's heartbeat in the
  watchdog gate; start-up and shutdown order unchanged.
* A regression test for the stale-on issue:
  - the HAL is stopped (SIGSTOP) with an "on" and then an "off" buffered;
  - on resume, the expired "on" is dropped, and the "off" is applied
    last.
* `chibio-hal-client` over cq.
* Done when: `chibio-hal` tests (`server_sim.rs`) and hal-core tests pass.

**WP5a reactor and supervisor on cq.** Opus. After WP2; can run alongside
WP3, as it uses a fake HAL until WP3 lands.
* Reactor:
  - `HalClient` and `SupervisorClient` over cq;
  - `serve_reactor` over cq with the worker pool, replacing `api-hal`
    threads and the `off_runtime` helper;
  - signals without tokio.
* Supervisor:
  - its server and clients over cq;
  - spawning and adopting the gateway.
* Done when: `chibio-control/tests/rpc.rs` and the supervisor unit tests
  pass.

**WP7 gateway.** Sonnet. After WP2.
* The `chibio-gateway` binary: the generated tarpc servers over `CqMux`
  clients, `locate`, the lanes and limits moved from `chibio-web`, and
  adoption by the supervisor.
* The web and `chibioctl` point at the gateway's sockets. The web routes
  are unchanged, and the web still polls through the gateway in phase A.
* Done when: `chibio-web/tests` pass against fakes served over cq through
  the gateway.

**WP9a stack tests for phase A.** Sonnet, with Opus for reviewing failures.
* testkit `StackRig` starts the gateway.
* `full_stack.rs`, `stack_faults.rs`, `lockups.rs` (T2, `--ignored`) and
  the CI smoke test (`scripts/ci/sim-smoke.sh`).
* New lock-up cases:
  - `SIGSTOP` of the HAL dispatcher's process with full buffers;
  - `SIGSTOP` of a reactor while the HAL replies to it;
  - the gateway killed while the web streams.
* Done when: the whole host suite passes, including the `--ignored` T2
  suites.

**V1 host measurements.** The latency benchmark (cq against today's
tarpc), and CPU per call. Done with the phase A merge.

**V2 the on-device simulator.** After phase A merges into the integration
branch, and with the user's OK to use the device (hardware lock, own
directory, no actuators):
* `deploy/fault-campaign.sh --set device-sim`;
* the latency benchmark on the device;
* the CPU of the stack at idle with 4 simulated reactors and one browser
  (`pidstat`), against today's numbers (priorities report §3.2).

### Phase B: the datastore

Can start alongside phase A, as storage work, but merges after it.

**WP4 datastore.** Opus.
* Collector proposal steps 2–3:
  - gaps in `seq` in `ReactorDb`, `records_lost`, duplicates dropped;
  - the history merge as a `chibio-store-read` function;
  - the `chibio-datastore` binary with the moved `ReactorDb`, the
    committer, the board and window, `subscribe` with its stream items,
    the incarnation, `EAGAIN` close.
* Tests:
  - the multi-process crash test (kill reactor, datastore, both; gaps
    marked; nothing duplicated);
  - subscription catch-up across a commit;
  - a slow subscriber being dropped and catching up from the database.

**WP5b reactor and supervisor on the datastore.** Opus. After WP4.
* Reactor:
  - `DataSink` as a send queue with `ds-send`;
  - `open` and `commit` at the forced points;
  - the state publisher (collector proposal §3.4);
  - the read calls removed.
* Supervisor:
  - starts and adopts the datastore;
  - the history relay removed;
  - `library` with its cache;
  - the WAL `TRUNCATE` at the end of an experiment.

**WP8 web and chibioctl on the datastore.** Sonnet. After WP4 and WP7.
* Web:
  - history and records from SQLite;
  - the live thread on the subscription, with SSE events unchanged;
  - `stream.rs`'s poller removed.
* `chibioctl`: `history`, `records`, `updates` and `watch`.
* Done when: the web tests (fake datastore over cq, a test database) and
  the browser app pass. The browser app is checked by hand in the preview
  with the simulator stack.

**WP9b stack tests for phase B.**
* testkit invariants:
  - V9 becomes "increasing, gaps only with a marker";
  - the crash test;
  - the fault campaign's runner starts the datastore.
* All T2 suites again.

**WP10 docs.** Sonnet, checked by the coordinating session.
* design.md, hal.md, DEVELOPMENT.md (new processes, `chibioctl
  cq-decode`, the subscription), usermanual.md (configuration of the
  commit interval), FAULT-TEST-PLAN.md (new failure cases), openissues.md
  (the stale-on entry closed, the new entries from section 9).

### Validation on the device

Only after the running experiment, and with the user's OK for each step,
following the `deploy-and-run-on-device` skill.

* **V3** the simulator stack on the device again, for phase B: the
  device-sim set, CPU and latency, flash write volume at a 60 s commit
  interval against today's (`/sys/block/mmcblk1/stat`).
* **V4** real hardware: the device-h0, h2 and h1 sets of the fault
  campaign, then a supervised run with the standard scripts on all
  connected reactors (stirring 0.5 with the legacy spin-up, heater within
  the rules of the skill), comparing control output with today's build.
* Done when: the campaign sets pass as they do on `master` today; CPU at
  idle is lower; no new open issues of severity "data" or "safety".

### Order and parallelism

```
WP0 ─► WP1 ─► WP2 ─┬─► WP3 ─┐
                   ├─► WP5a ┼─► WP9a ─► V1 ─► V2 ─┐
                   └─► WP7 ─┘                     │
WP0 ─► WP4 ─► WP5b ─► WP8 (needs WP7) ─► WP9b ─► V3 ─► V4
WP10 alongside, closing with V4
```

## 12. Questions for the user

* **Q1 Watchdog.** The draft names the watchdog as a party that talks to
  the HAL. Today it is a thread inside the HAL, gated on the HAL's own
  health.
  - Is a separate watchdog process meant: one that toggles the pin and
    asks the HAL over cq whether it is alive?
  - It would see a hung HAL dispatcher from outside. But the pin is
    owned by the HAL process (I2C/GPIO stay in one process), so that
    process would need the GPIO line, and both would have to agree who
    toggles it.
  - **Proposed:** keep it in the HAL and add the dispatcher's heartbeat
    to its gate (5.4).
* **Q2 Gateway.**
  - Separate process (proposed), or inside the supervisor? Separate
    keeps outside load away from the supervisor and survives a
    supervisor restart. Inside saves a process and a hop.
  - Should the web and `chibioctl` speak cq directly instead? They are
    Rust. That drops the gateway and the hop, but puts outside clients
    on the stack's sockets, against the draft.
* **Q3 Supervisor health on the board.** Should the supervisor also
  publish its health and reactor list to the datastore? The web would
  then poll nothing at all. Proposed: yes, in WP5b.
* **Q4 Codec.** MessagePack with named fields everywhere (proposed), or
  postcard with separate wire types for the HAL's hot calls? The
  measurements say the codec is a few percent of a call.
* **Q5 Order of work.**
  - Phase A first and measured on the device-sim before phase B
    (proposed), or both together?
  - Should WP4 also wait for phase A, so that only one big change is in
    flight at a time?
