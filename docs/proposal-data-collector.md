# Proposal: a data collector process between the reactors and the database

> **Historical record**, not maintained. The datalogger as built is
> described in [design.md](design.md) and [rpc-methods.md](rpc-methods.md).

> **Superseded in part.** This proposal was copied unchanged from the
> branch `claude/stream-to-db-design-7a97b1` (commit 3038475) as the
> specification of the datastore. Where it differs from
> [proposal-rpc-redesign.md](proposal-rpc-redesign.md), that document wins
> (user, 2026-12-15). In particular:
> * the collector is `chibio-datastore` and talks over the command queue,
>   not tarpc;
> * the web's live data and uncommitted records come from one `listen`
>   subscription, instead of `changes`, `recent` and `state`
>   (rpc-redesign 6.1);
> * the supervisor publishes its health and the reactor list through the
>   datastore (rpc-redesign Q3);
> * the script library is served as paths, plus `script_info` per script
>   (rpc-redesign 7.1), not as one `library` answer with every script's
>   declarations;
> * `experiment_state` is read from the database by the RPC service
>   (rpc-redesign 5.1).

Status: proposal for discussion, 2026-12-15. Decided so far (user,
2026-12-15):
* a separate collector process; it receives the records *and* the current
  state of every reactor, commits the records in batches, and serves only
  what is not in the database yet (uncommitted records, current state);
* the web reads committed data from the database itself, read-only (3.6);
* records are sent without acknowledgement; `seq` may have gaps, and the
  collector marks them (3.2, 3.3);
* the supervisor writes its own rows directly (6.1);
* the script library is served by the supervisor (3.8).

Nothing implemented. Changes
shared contracts (`chibio-api`, docs/design.md §2, §3, §7, §9), so it needs
the user's sign-off before any work starts.

## 1. Why

The web UI's data is computed inside the control stack today
(docs/measurements/process-priorities.md on `claude/process-priorities-d70bfb`,
§7.1, §8):

* **History for charts:** web → supervisor `experiment_history` (RPC, JSON)
  → reactor `history` (RPC, JSON). The reactor reads SQLite and merges the
  records still in memory (its tail, scanned under `DataSink.fast`).
* **Live view:** every second the web calls `variable_updates` on every
  reactor, which scans the same tail under the same lock.
* **Current state:** every second the web also calls `status` and
  `variables` (a full copy of the `Store` with metadata, owners and
  values) on every reactor. That polling is most of the reactors' RPC
  CPU (priorities report §8.2).

All of that runs in the reactor and supervisor processes, in the control
stack's scheduling group, so lowering the web's priority doesn't hold it
back. A more demanding web UI (longer histories, more browsers, more
charts) loads the processes that run the scripts.

The tail exists only because the database is up to 60 s behind the
reactor. Making the database current by committing every second would
multiply the flash writes (section 5). The alternative proposed here
separates what is *live* from what is *durable*, and what the web *reads*
from what it *commands*. Each reactor pushes to a separate collector
process:

* its **records**, as they are produced; the collector writes them to the
  database in batches;
* its **current state** (variables, status, script state) whenever it
  changes; the collector keeps only the latest, in memory.

The collector runs no queries. The web reads committed data (history,
records) from the database itself, read-only, and asks the collector only
for what is not committed yet and for the current state. It sends commands
(set a variable, manual control, activate a script, ...) to the reactors
as before.

## 2. Today, in short

```
reactor process                                         (design.md 7.3, 7.7)
  Store (current values, memory)
    │ after every successful handler run: snapshot of the record-flagged
    │ variables; plus record(), manual measurements, events
    ▼
  DataSink.fast: pending + tail (1000 records), seq assigned here
    │ every 60 s (flush_interval_s) and at lifecycle changes,
    │ with the controller checkpoint when dirty: one transaction
    ▼
  ReactorDb: own read-write connection ──► experiment.sqlite-wal (no fsync)
                                            │ wal_checkpoint(PASSIVE), 15 min
                                            ▼
                                           experiment.sqlite
web ── history ──► supervisor ──► reactor (SQLite + tail)
web ── variable_updates, status, variables, every s ──► each reactor
```

A failed handler run never reaches `DataSink`: its variable writes and
`record()` rows are buffered in the run and dropped (controlscripts.md §7).
So whatever is in `DataSink` is final.

## 3. The proposal

### 3.1 Processes and data flow

```
reactor process (×4)                     chibio-collector (1)               chibio-web
  DataSink: seq, time context ─ append ─►  per device:
    (sent, then forgotten)                   records: uncommitted, and a      ◄── changes (long poll)
                                             window of recent ones; newest    ◄── recent(after_seq)
  Store, status, scripts ── publish ────►    checkpoint; state: variables,    ◄── state(device)
    (latest value wins)                      status, script state
                                           │ every commit_interval (60 s),
  (no tail, no SQLite,                     │ one transaction, all devices
   no reads served to the web)             ▼
                                         experiment.sqlite(-wal) ◄── read-only ── chibio-web
       ▲                                                             (history, records:
       │                                                              chibio-store-read)
       └──────────── commands (set_variable, manual, measure, activate, join, ...) ── chibio-web
supervisor ── its own rows (experiment, names, notes), directly (6.1)
```

* **`chibio-collector`**: a new process. The supervisor starts it before the
  reactors and supervises it like the HAL (restart with back-off, adoption
  after a supervisor restart). It serves `CollectorService` on
  `<dir>/collector.sock`. It owns the read-write connection for everything
  the reactors write today: `devices.joined_at`, `run_config`, `scripts`,
  `records`, `sample_values`, `variables`, `segments`, `checkpoints`. The
  `ReactorDb` code moves there unchanged in substance.
* **The reactor** no longer opens the database. `DataSink` keeps the time
  context, `next_seq` and a short queue of records not yet sent. A sender
  thread sends them to the collector as soon as they exist and then
  forgets them. A script or API thread only pushes into the queue, as
  today, and never waits for the collector.
* **The reactor also publishes its current state** (3.4): changed
  variables, its status, and its scripts' committed state. Latest value
  wins; nothing of it is written to disk.
* **The collector runs no queries.** It takes the data in, commits it, and
  hands out only what the database doesn't have yet. Its work is small and
  doesn't grow with what the web asks for.
* **The web** reads committed history and records from the database
  through `chibio-store-read`, adds the collector's uncommitted records,
  and gets the live updates and current state from the collector. It
  doesn't poll the reactors. All of the web's query load runs in the web's
  own process. It still sends its commands to the reactors (the control
  API, unchanged), and gets their direct answers (the stored value, a
  refusal); the effect reaches its view through the collector a few
  milliseconds later. The supervisor no longer relays history.

### 3.2 Reactor → collector: records

Records are sent and forgotten: no acknowledgement, no resending. What
the collector loses (it crashed before committing, or was down while the
reactor produced records) becomes a gap in `seq`, marked in the database
(3.3).

| Call | Kind | Meaning |
|---|---|---|
| `append(device, folder, records, checkpoint?)` | one-way | New records in `seq` order, and the newest checkpoint if one is due. The reactor doesn't wait for an answer. |
| `open(device, folder) → Loaded` | request, waits | At a join or resume. The collector first commits whatever it still holds for this device, then returns what `ReactorDb::load` returns today (device row, run configuration, checkpoint, segments) and the highest `seq` it has seen for the device, committed or not. The reactor continues after it. |
| `commit(device, folder, records, checkpoint, run_config?) → Result` | request, waits | The forced points: join (with the run configuration), resume, leaving, clean shutdown. The collector commits at once (and checkpoints the WAL) and answers after the commit. An error comes back to the reactor as today: a join that fails leaves nothing behind. |

* **Sending.** The sender thread takes what `DataSink` has queued and sends
  it. While the collector is not reachable (restarting), records are
  dropped after a short bound (a few seconds' worth, so that a quick
  reconnect loses nothing); they become a gap. The reactor raises its
  existing alert ("writing data failed") once per episode and logs how many
  records were dropped. It never blocks and never grows without bound.
* **Collector restart.** The uncommitted records it held are lost, at most
  one commit interval of every reactor. The next record of each reactor
  arrives with a `seq` above the database's highest: a gap, marked as in
  3.3. The reactors run on unchanged.
* **Reactor restart.** What the collector had received survives in the
  collector; `open` commits it before the reactor loads. Lost are only
  records the reactor had produced but not yet sent (milliseconds).
* **Both restart** (e.g. the reactor crashes while the collector is
  down). The reactor continues after the database's highest `seq`, so the
  `seq` of records that were never stored may be given out again. Nothing
  in the database is duplicated; only a web client that showed those
  records live sees different values under the same `seq`. The collector
  has a new incarnation then, and the web reloads its history when the
  collector's incarnation changes (3.6).
* **Checkpoint.** It goes in the same ordered stream. Its `last_record_seq`
  (and `last_flushed_seq`) is the last record the reactor produced before
  it. The collector writes the newest checkpoint of each device in the
  commit that holds the records up to that `seq` (or their gap marker).
  Records after the checkpoint may be in the same commit; resume already
  handles that (`resume` event: `checkpoint_seq` ≤ `data_seq`). The reactor
  sends a dirty checkpoint at most every 60 s (as today, now a constant of
  the reactor, not the commit interval), so the CPU cost of building and
  compressing checkpoints doesn't change. A checkpoint the collector loses
  is replaced by the next one; if the reactor restarts in between, it
  resumes from the older one in the database, as after a reactor crash
  today.
* **Validation.** `validate_record` and the `record_dropped` substitution
  move to the reactor's send path. The collector still checks; a record it
  can't store is replaced by a `record_dropped` event with the same `seq`,
  as `DataSink` does today. It never refuses a batch or stops a device's
  stream.

### 3.3 Gaps in `seq`

Today the database refuses a gap: `ReactorDb::commit` accepts only
`seq = last_seq + 1` (`storage/db/reactor.rs:204`), and the crash test and
the invariant V9 (`chibio-testkit`) check contiguity. That makes a single
lost transaction fatal: if the database ever has fewer records than a
writer believes (a commit that the WAL didn't keep, a collector that lost
its buffer), every later commit is refused and the device's stream is
stuck. The rule becomes:

* **`seq` is strictly increasing per device and never duplicated in the
  database; it may have gaps.** The primary key (`dev`, `seq`) stays.
* **A gap is marked.** When the collector receives a record whose `seq` is
  above the next one it expects (its highest received + 1; after its own
  restart, the database's highest + 1), it writes a `records_lost` event
  (`source` = `collector`) with the first missing `seq` as its own `seq`,
  and `data` = `{from, to, reason}` (`collector_restart`,
  `collector_unreachable`, `unknown`). The stream then explains itself, in
  the database, in the CSV export and in the `samples` view.
* **Duplicates are dropped, not refused.** A record with a `seq` at or
  below what the collector already has for the device is dropped with a
  log line and an alert; the rest of the batch is stored.
* **Readers don't assume contiguity.** The tail logic that did
  (`covered = first.seq <= after + 1`) goes away with the tail;
  `chibio-store-read` reads ranges by `seq` and is unaffected. Tests change
  from "contiguous" to "increasing, gaps only with a marker"
  (`assert_contiguous`, V9, the crash test).

### 3.4 Reactor → collector: current state

Besides the records, the reactor publishes its current state. These are
not records: records are a sampled history of the `record`-flagged
variables, taken at successful handler runs. The `Store` is the current
value of *every* variable, changes between handler runs too (adapters,
API and manual writes), and carries metadata, owners, update times and a
version that the records don't.

| Stream | Content | When |
|---|---|---|
| variables | the changed entries of the `Store` (value, owner, updated time), with the store `version`; metadata only when it changes | changes collected and sent at most every 250 ms (latest value per variable) |
| status | `ReactorStatus` (run state, experiment, scripts, alerts, heater lock, slot, ...) | when it changes, compared without its fast-moving fields (`t_exp`, timers, last run, last checkpoint), and with them at least every 10 s, as the web does today |
| script state | a script's committed `state` map | after a successful run that changed it (compared by hash) |

* **Delivery: latest value wins.** A sender keeps, per stream, only what
  changed since its last send, never a queue. If the collector is slow or
  down, changes merge into the next send; nothing grows and the reactor
  never waits.
* **Full snapshot on (re)connect.** After a collector or reactor restart
  the reactor first sends its whole state (the `variables`, `status` and
  script states it serves today), then changes.
* **Connected or not.** The collector marks a reactor's state as stale the
  moment its connection drops, and the web shows it as such, never stale
  values as live. The supervisor's reactor list stays the source of which
  reactors exist.
* **Order with records.** The two kinds are separate streams. A chart
  takes values from the records, the controls from the state; nothing
  needs them in one order.

### 3.5 Collector → database

* One transaction per `commit_interval` with the uncommitted records and
  newest checkpoints of all devices. The default is 60 s, configurable
  (`--commit-interval`, `CHIBIO_COMMIT_INTERVAL` in `/etc/default/chibiosq`).
  Forced commits as above.
* `synchronous=NORMAL` and WAL as today. The collector also runs the
  periodic `wal_checkpoint(PASSIVE)` (15 min) after a commit; the
  supervisor no longer does (6.1).
* A failing commit is kept and retried at the next interval, with an alert
  (in the collector's health, which the supervisor's `health` includes), as
  `DataSink` does today. Its records stay in the collector's memory
  meanwhile. (Superseded 2026-12-17: a failed commit is never tried again;
  its records are lost and marked by `records_lost`, docs/design.md 7.3.)

### 3.6 The web: database plus collector

**Committed data from the database.** The web opens experiment databases
read-only through `chibio-store-read` (`DbReader`), one connection per
request, as the supervisor does for ended experiments today:

* **History** (`GET /experiments/{folder}/history`): the committed samples,
  bucketed, from the database; for the current experiment plus the
  collector's records above the database's highest `seq`, merged into the
  same buckets. The merge is a `chibio-store-read` function
  (`history_with(db, recent_records)`), the one the reactor's `history`
  uses today (`storage/history.rs`, `with_tail`), so the web holds no data
  logic of its own. The collector's records include the clock records
  (`clock_confirmed`, `clock_unresolved`), because an uncommitted
  confirmation also corrects committed samples.
* **Records** (`GET …/records`, the stream's start-up): the same, raw.
* **Ended experiments:** the database only, without the collector.
* **The reader rules** of design.md 7.11 apply to the web: every statement
  run to completion before the next, no transaction open between
  statements, nothing streamed from an open cursor, history paged in
  chunks with a time limit. Readers never block the collector's commits;
  only a read transaction left open would keep the WAL from being reset.
* **Data root:** the web reads `CHIBIO_DATA_DIR` (from
  `/etc/default/chibiosq`, which `chibiosq-web.service` already reads;
  default `/var/lib/chibiosq`, as for the supervisor). It needs write
  access to the experiment folders for the `-shm` file; it runs as root.

**Uncommitted data and current state from the collector:**

| Call | Replaces | Content |
|---|---|---|
| `changes(after, wait_ms)` | the web's per-second `status`, `variables` and `variable_updates` on every reactor | Everything that changed since `after` (the collector's incarnation, and per device the state version and record `seq`): changed variables, status, script states, new sample values, connected or not. It returns as soon as there is something, or after `wait_ms`. One long poll serves all browsers. A different incarnation means "reload" (a collector restart). |
| `state(device)` | `status`, `variables`, `script_state` for display | The full current state of one reactor (the stream's snapshot, `GET /reactors/{id}` …). |
| `recent(device, after_seq)` | the reactor's tail | The records the collector holds with `seq > after_seq`: the uncommitted ones and a window of recently committed ones (at least two commit intervals), with `covered` = whether the window reaches down to `after_seq`. The web calls it after reading the database's highest `seq`; if a commit happened in between, the window still covers it, so nothing is lost or doubled. |

The web's stream poller (`stream.rs`) then calls the supervisor's `health`
and the collector's `changes`. The SSE events it sends the browsers
(`reactor`, `vars`, `values`, `updates`, ...) can stay as they are.

What the web still calls on a reactor: only the commands (`set_variable`,
`manual_set`, `release_manual`, `manual_keepalive`, `measure`,
`activate_script`, `deactivate_script`, `deactivate_all`, `join`,
`validate_config`). The script library comes from the supervisor (3.8).

**The rule "the web UI holds no business logic"** (design.md 9.1) stays;
its consequence "the web does not open the database" changes to: the web
reads experiment databases read-only through `chibio-store-read`, for
history and records; it doesn't derive state from records or events; the
bucketing, clock corrections and the merge with uncommitted records are in
the library.

### 3.7 Priority

The web's query load now runs in `chibio-web`, which layer 1 of the
priorities report holds back (autogroup nice 19, memory limits). The
collector's own work is small and bounded: receiving about 23 records per
minute and reactor, a commit per interval, the latest state, and the
`changes` long poll (one caller). It doesn't grow with what the web asks.
It runs in its own session (`setsid()`, its own autogroup) at normal
weight, so a busy web can't delay it, and with the stack's
`OOMScoreAdjust`, since it holds up to one commit interval of data. The
reactors never wait for it except at the forced points (3.2).

### 3.8 The script library: from the supervisor

`library` lists the script library (the system scripts, then the user's)
with every script's declarations, loaded without attaching anything
(`coordinator/library.rs`). It reads files from disk and is the same for
every reactor (the supervisor passes all reactors the same script
directories), so it is not reactor state. It moves to `ControlService` on
the supervisor (`GET /library` in the web; `GET /reactors/{id}/library`
goes). Then the web reads nothing at all from the reactors.

* **Loading without a reactor.** The listing loads each script's top level
  through the script host (`ScriptHost::inspect`), which today runs with the
  reactor's environment. The supervisor needs a host without hardware for
  this (as `chibioctl script test` builds one on the simulator). Whether
  `inspect` uses anything reactor-specific (the store's raw variables, the
  LED version) is to be checked when implementing; if it does, that part
  goes into the reactor's `validate_config`, not the listing.
* **Cost.** Loading every script compiles it with Rhai, in the supervisor,
  i.e. in the control stack's group. The call is rare (the set-up page),
  and the supervisor caches the result per file (path, size, mtime), so a
  repeated call costs a directory walk and a few `stat`s.
* **`validate_config` stays on the reactor.** It is the dry run of `join`,
  which runs the same checks on the reactor, and the web calls it only on
  the set-up page. Moving it too would mean two places where the join
  checks run.

## 4. What changes, and where

| Today | After |
|---|---|
| `DataSink.pending`, `tail`, `tail_after`, `tail_before`, `tail_newer` (`coordinator/sink.rs`) | a short send queue; no tail |
| `DataSink.writer` (`ReactorDb`) in the reactor | in the collector |
| `ReactorDb::commit` refuses a gap in `seq` | gaps allowed and marked with `records_lost`; duplicates dropped (3.3) |
| `ReactorControl::history`, `variable_updates`, `records` (`coordinator/control.rs`) | gone from the reactor |
| `ControlService::experiment_history` (`supervisor.rs:1490`) | gone; the web reads history itself (3.6) |
| reactor's read-only connections | none: the reactor opens no database |
| web: history and records through RPC | read-only from the database (`chibio-store-read`) plus `recent` from the collector |
| `chibio-web/src/stream.rs`: `status`, `variables`, `variable_updates` per reactor per second; `records` at start | one `changes` long poll to the collector |
| web routes that show a reactor (`GET /reactors…`, `…/variables`, `…/scripts`, `…/scripts/{name}/state`) | `state(device)` on the collector |
| reactor RPC server: every read of the web, every second | commands, and `status`/`variables` for `chibioctl` and diagnostics |
| `ReactorControl::library` (`coordinator/library.rs`), `GET /reactors/{id}/library` | `ControlService::library` on the supervisor (cached), `GET /library` |
| — | reactor: a publisher of variables, status and script state (3.4) |
| `chibioctl` history/updates/records | the database (`--data-dir`, as `chibioctl export` does) plus the collector |
| supervisor's `experiment_state`, CSV export | unchanged (SQLite, up to one commit interval behind) |

Contracts and documents: `chibio-api` (`ReactorControl` loses `history`,
`variable_updates`, `records`, `library`; `ControlService` loses
`experiment_history` and gains `library`; `CollectorService` is new, with
the state types of 3.4; the `seq` rule of `Record` and the new
`records_lost` event), `chibio-rpc` (service, socket, client),
design.md §2.1, §2.3, §3.1, §7.2, §7.3, §7.6, §7.7, §7.8, §7.11, §9.1, §9.2,
usermanual.md (configuration), the systemd unit (nothing new: the
supervisor starts the collector).

## 5. Flash writes

Host replay with the real schema (`tools/validation/wal_replay.py`): four
reactors at the standard scripts' rate (23 records with about 9 values
each per minute and reactor), a 1.3 KB checkpoint per reactor every 60 s,
a WAL checkpoint every 15 min; one measured hour after two hours of
warm-up. It reproduces today's cadence within 5 % of the earlier replay in
design.md 7.3 (956 against 915 pages per reactor-hour).

| Layout | Commits/h | WAL frames/h | Pages/commit | WAL KB/s | DB pages/h (WAL checkpoints) |
|---|---|---|---|---|---|
| today: each reactor every 60 s | 244 | 3766 | 15.4 | 4.2 | 603 |
| each reactor every 1 s (database always current) | 5146 | 24173 | 4.7 | 27.0 | 561 |
| each reactor at every handler run | 5521 | 26484 | 4.8 | 29.6 | 559 |
| **collector, every 60 s** | 61 | 3357 | 55.0 | 3.8 | 613 |
| collector, every 300 s | 13 | 1070 | 82.3 | 1.2 | 634 |
| each reactor every 300 s (for comparison) | 52 | 1232 | 23.7 | 1.4 | 613 |

* WAL bytes scale with the number of commits: every commit rewrites the
  last leaf of `records`, `sample_values` and `records_t_exp` of its
  device, page 1 and the `segments` page, whatever it adds. A database
  that is always current costs about 6.4 times today's WAL writes. The
  kernel's write-back doesn't help: each commit appends new WAL frames at
  new offsets, so they are written out as they are, only in larger
  sequential pieces (no fsync with `synchronous=NORMAL`; the 15-min WAL
  checkpoint fsyncs). `synchronous=FULL` would add an fsync and an ext4
  journal commit to every commit on top.
* What the WAL checkpoints copy into the database file (the distinct pages)
  is the same in every layout, about 600 pages per hour.
* One writer for all reactors saves about 11 % at the same interval. The
  larger lever is the interval itself (300 s: about a quarter of today),
  which becomes possible because the live view no longer depends on it.
  The 60 s default keeps today's power-loss behaviour.
* These are pages on the host, not eMMC bytes. For an earlier
  layout the device measured roughly 1.25 times the replayed pages
  (174 MB/day per reactor against 1417 pages per reactor-hour; ext4
  journal and metadata; an inference, not a measurement of the ratio).
  Re-measuring on the device is in docs/todos.md ("Flash write volume is
  above the goal").

## 6. Open points

### 6.1 The supervisor's own writes (decided: directly)

The supervisor writes rarely: the `experiment` row (create, end, notes,
default configuration) and `devices.name`. **It keeps writing them directly
on its own connection** (user, 2026-12-15). SQLite's write lock serialises
it against the collector, as it does against the reactors today, and these
writes are rare and small. Not chosen: routing them through the collector
as a single writer, which would make creating an experiment depend on the
collector running.

The WAL checkpoints move to the collector, which knows when it has
committed: the periodic `PASSIVE` every 15 min, and the one after forced
commits. The supervisor keeps the final `TRUNCATE`. Ending an experiment
then runs: the supervisor tells the reactors to leave → each reactor's
forced final `commit` → the collector commits and checkpoints → the
collector closes the experiment (`close(folder)`) → the supervisor marks
it ended and runs `TRUNCATE`.

### 6.2 Others

* **Crash windows (with 60 s):**

  | Event | Today | Collector |
  |---|---|---|
  | reactor process crash | up to 60 s of that reactor's records | nothing that was sent (milliseconds) |
  | collector crash | — | up to 60 s of every reactor's records, marked as gaps; the reactors run on |
  | collector down (restart) | — | records beyond the reactors' short send bound, marked as gaps |
  | supervisor or HAL crash | nothing | nothing |
  | power cut, kernel crash | since the last WAL checkpoint (≤ 15 min; ~30 s in practice) | the same, plus up to one commit interval held in the collector's memory |

  With a longer commit interval the collector rows and the last row grow
  by that interval. That is the cost of the flash savings, and the reason
  for making it configurable. Acknowledged delivery (the reactor keeps
  records until they are committed and resends after a collector restart)
  would remove the collector rows at the cost of a resend protocol; not
  chosen (user, 2026-12-15): a collector crash is expected to be rare,
  since it runs no queries, and gaps are now harmless.
* **Live latency:** the collector has a record within milliseconds of its
  production, a state change within 250 ms, and the long poll returns at
  once. That is faster than today's once-a-second poll.
* **How often the `Store` changes** is not measured. With the standard
  scripts most changes come from handler runs (about 23 per minute) and
  the adapters' readings; the 250 ms batching bounds the sends at 4 per
  second per reactor in any case. To measure: the store `version` over a
  few minutes on the device.
* **CPU and locks in the stack:** the reactor loses its SQLite commits
  (about 1/min, milliseconds each), the tail scans under `DataSink.fast`
  (every second per reactor, plus every history request), and all the
  history and records serving with its JSON encoding. It gains one small
  one-way `append` per handler run (about 23/min, a few hundred bytes of
  JSON) on its own sender thread. The per-second `status` and `variables` calls
  (a full `Store::snapshot` each, every second) give way to
  publishing what changed (3.4). `DataSink.fast` is then held only to push a
  record and to hand the queue to the sender. The supervisor loses the
  history relay. The collector runs no queries; the web's history and
  records reads run in the web's process. Not measured: the numbers would come from the
  benchmark proposed in the priorities report, §8.4.
* **Memory:** each reactor drops its 1000-record tail. The collector holds
  per device the uncommitted records and a window of recently committed
  ones (about 25 records per minute each), and the current state (a copy
  of the `Store` and the status). A few MB of RSS for the process.
* **Supervision and adoption:** the collector must be adoptable after a
  supervisor restart like the HAL (socket and pid lock). The reactors keep
  running while it's down (their records beyond the short bound become a
  gap). A join or resume waits for `open`, like a resume waits for the HAL
  today.
* **Is one process enough?** One collector for all reactors is one point
  where they all lose data if it crashes. It's not on the control path: a
  reactor's scripts never wait for it.

## 7. Steps, if agreed

1. Contracts: `CollectorService` in `chibio-api` and `chibio-rpc`;
   `ReactorControl` without `history`, `variable_updates`, `records`,
   `library`; `ControlService` without `experiment_history`, with
   `library`; `seq` with gaps and `records_lost`; design.md sections of §4.
   User sign-off.
2. Storage: gaps in `seq` (3.3) in `ReactorDb` and the tests; the history
   merge in `chibio-store-read` as a function the web can call.
3. `chibio-collector` with the moved `ReactorDb`, the protocol of 3.2 and
   its tests (including the multi-process crash test, now killing reactors
   and the collector and checking gaps are marked).
4. Reactor: `DataSink` as a send queue, the sender thread, `open` and
   `commit` at the forced points; the state publisher (3.4).
5. Supervisor: starts and adopts the collector; history relay removed;
   `library` with its cache;
   its own rows stay direct (6.1).
6. Web and `chibioctl`: history and records from the database plus
   `recent`, live data and state from the collector (`changes`, `state`),
   the library from the supervisor; commands unchanged.
7. On the device, after the running experiment and with the user's OK:
   flash write volume (`/sys/block/mmcblk1/stat`) at 60 s against today,
   the rate of `Store` changes,
   and the overload tests of the priorities report §7.5.
