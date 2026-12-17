# Proposal: an MCP server for Chi.Bio

**Status: proposal, not built.** The user has decided where it runs and
what the first version does (MCP over HTTP in its own process; everything
the web interface can do except manual control; editing scripts as a
main goal; a safeguard for deleting experiments). The decisions still
open are listed in section 7. It assumes the manager's client API as it
stands on `master` (design.md 3.1, [rpc-methods.md](rpc-methods.md),
"Manager").

An MCP server (Model Context Protocol) lets an AI agent (Claude Code and
other MCP clients) observe and operate a Chi.Bio installation through
typed tools, as a person does through the web UI or `chibioctl`. Its
main purpose is **writing control scripts with an agent**: the user
describes what a reactor should do, the agent writes the script, checks
it, runs it on the simulator and puts it into the library, and later
reads the experiment's data to see how it behaved.

## 1. What an agent does with it

| Use case | Through |
|---|---|
| Write, change and check control scripts, try them on the simulator, put them into the library | the new script tools (section 4) |
| "How are the reactors doing?": current values, scripts, alerts, health, clock | `state` |
| Explain what happened: OD, temperature, pumping over the last hours; why a script switched off; why a reactor faulted | `history`, `records`, `logs`, the experiment's scripts |
| Analyse an experiment, current or past: growth rates, dilution, comparison of reactors | `history`, `records`, `experiment_state`, the CSV export |
| Set script variables, switch scripts on and off, stop a reactor, measure | `set_value`, `activate_script`, `deactivate_script`, `deactivate_all`, `measure` |
| Create and end experiments, add reactors, name them, write notes | the lifecycle calls |
| System actions: rescan, confirm the time, restart a reactor, reset a fault or the heater lock | the forwarded supervisor calls |
| Delete an experiment | `delete_experiment`, behind a confirmation by the user (5.3) |

Not in the first version: manual control (pumps, stirrer, LEDs by hand),
raw SQL (`query`, which the web does not offer either) and the HAL's own
methods. An agent is not a control loop: control that has to run
unattended belongs in a script, which the agent can write.

## 2. Where it runs

A binary `chibio-mcp`, run as its own systemd unit `chibiosq-mcp.service`
next to `chibiosq-web.service`, and like it outside the supervisor:

* It speaks MCP's **streamable HTTP** transport on its own port (say
  `--listen 0.0.0.0:5001`, a choice for the user).
* Toward the stack it is a client of the manager like `chibio-web` and
  `chibioctl`: the generated tarpc clients (`AsyncControlClient`,
  `AsyncReactorsClient`) on `control.json.sock` and `reactors.json.sock`.
  Every tool is one or a few manager calls and a reshaping of the answer,
  so the rule of design.md 9.1 holds for it: no business logic, no
  database, nothing the backend does not export. What it needs and the
  manager does not offer becomes a manager extension (section 4).
* It can be restarted, stopped or left out at any time without
  affecting experiments or the web UI. It holds no state besides the MCP
  sessions of the connected clients.

Cost on the device: one more process, permanently: tokio on one or two
threads, an estimated 3–6 MB RSS (to be measured). The binary is
estimated at 4–5 MB stripped (`chibioctl` with the same clients is 4.1
MB, `chibio-web` 4.1 MB; rmcp, schemars and axum's HTTP stack are mostly
shared with what these already link). The script test (4.3) adds
`chibio-script-test`, 8 MB, if it runs on the device. Calls go through the
manager's limits (32 in flight per connection); `chibio-mcp` keeps its own
connections, so an agent cannot crowd out the web UI.

The RPC redesign is on `master`. `chibio-mcp` uses the manager's generated
clients, so a change of the API breaks its build in the same workspace and
is fixed there (no shims).

## 3. Tools for everything the web can do

Answers are compact JSON, shaped for a model's context: units with the
values, no presentation metadata (`step`, `precision`, `plot`), long lists
cut with a count of what was left out. `device` is a device ID,
`experiment` a folder name, left out for the current one. Errors are the
backend's `ControlError`, kind and message, as the tool's error text.

### 3.1 Reading

| Tool | Arguments | Returns | Manager calls (web route) |
|---|---|---|---|
| `system_status` | — | current experiment, clock trust, HAL and process health, the datalogger, each present reactor: slot, name, join status, active scripts, alerts | `state(None, "")`, `current_experiment`, `time_status`, `state(dev, "status/")` (`/state`, `/time`) |
| `reactor_state` | `device`, `prefix` (default `var/`) | each variable: value, unit, owner, writable, range or choices, description | `state(Some(device), prefix)` (`/state`) |
| `history` | `device`, `variables[]`, `from`, `to` (experiment time or relative, `-6h`), `points` (default 200, at most 2000), `experiment` | per variable a downsampled series (time, min, mean, max) | `history`, pages joined (`…/history`) |
| `records` | `device`, `since`, `limit` (default 100), `experiment` | events: scripts switched off and by whom, heater lock, faults, … | `records` (the web shows them in the stream) |
| `logs` | `device`, `script`, `process`, `max_priority` (default 4), `text`, `since`, `limit` (default 100) | journal lines | `logs` (`/logs`) |
| `list_experiments` | — | every experiment with its state | `experiments` |
| `get_experiment` | `experiment` | metadata, notes, members, their scripts and stored state | `experiment`, `experiment_state` (`…/state`) |
| `export_experiment` | `experiment` | the CSV files per device, as MCP resources the client can fetch (section 3.4) | `export` (`…/data.zip`) |

### 3.2 Operating reactors

| Tool | Arguments | Manager calls |
|---|---|---|
| `set_variable` | `device`, `name`, `value` | `set_value` (inputs, bidirectional variables, events such as `od.calibrate`) |
| `activate_script`, `deactivate_script` | `device`, `script` | the same |
| `stop_reactor` | `device` | `deactivate_all` |
| `measure` | `device`, `kind` (`od`, `temperatures`, `spectrum`, `fp`) and its parameters | `measure` |
| `set_reactor_name` | `device`, `name` | `set_name` |
| `join_reactor` | `device`, `scripts[]` (empty: the standard set) | `validate_config`, `add_device` |

### 3.3 Experiments and the system

| Tool | Manager calls |
|---|---|
| `create_experiment` (name, reactors and their scripts, optional time to confirm) | `create_experiment` |
| `end_experiment` | `end_experiment` |
| `set_notes` | `set_notes` |
| `delete_experiment` | `delete_experiment`, after the confirmation of 5.3 |
| `confirm_time`, `rescan` | forwarded to the supervisor |
| `restart_reactor`, `reset_fault`, `reset_heater_lock` | forwarded to the supervisor |

### 3.4 Resources

| URI | Content |
|---|---|
| `chibio://library/{path}` | a script of the library |
| `chibio://experiments/{folder}/scripts/{path}` | a script of an experiment's copy (`experiment_scripts` with sources) |
| `chibio://experiments/{folder}/export/{file}` | a CSV file written by `export` (the web reads the same files for its zip) |
| `chibio://docs/controlscripts`, `chibio://docs/usermanual` | the script reference and the user manual, compiled into the binary: what an agent needs to write a script without the repository |

Resource subscriptions (live updates through `watch_next`) are left out
of the first version. A `wait_for_change` tool (a cursor and a wait of at
most 10 s, mapped onto `watch_next`) can follow if agents need it.

## 4. Editing scripts

This is the part the web interface cannot do today, and it needs the
backend.

### 4.1 What exists

The library is every `*.rhai` file under the system script directory
(the shipped scripts) and the user's (`<data-dir>/scripts`), listed and
parsed by the manager on every `scripts()` call (controlscripts.md 2.2).
Today a user adds a script by copying a file there. At the creation of an
experiment the whole library is copied into the experiment's folder with
a SHA-256 per file; reactors run only these copies, and the copies never
change. So editing the library never affects a running experiment, which
makes it safe to let an agent edit it.

### 4.2 Proposed manager extension

New methods on the manager's client API (`control.json.sock`), so that
every client (MCP now, the web UI's editor later) edits scripts the same
way:

| Method | Meaning |
|---|---|
| `read_script(path) -> {source, sha256, system: bool}` | a library script's text |
| `write_script(path, source, expected_sha256: Option<String>) -> LibraryScript` | writes a file in the **user** directory, atomically (temporary file, rename), and answers the parsed entry (title, exports, or the load error). `expected_sha256`: the hash the writer last read; a mismatch is `Conflict` (somebody else changed it), `None` only for a new file. Refused: absolute paths, `..`, more than three levels, a name that is not a valid script name, a path of a system script (the system file would win and the user file be ignored) |
| `delete_script(path, expected_sha256)` | removes a user script; system scripts are refused |

The source travels on the manager's tarpc API only (as
`experiment_scripts(include_sources)` already does), never on the command
queue: the manager reads and writes the files itself. Size: a script is
a few KB to 40 KB (`legacy_control`); the tarpc JSON API has no 4 KiB
message limit. This is a change to the manager's API and to design.md
(section 2.3: the library gets an owner that writes it, the manager) and
needs the user's sign-off.

The MCP tools map onto it one to one: `list_scripts` (`scripts()`),
`read_script`, `write_script`, `delete_script`, `validate_scripts`
(`validate_config` against the library, for a set of scripts as a reactor
would get them).

### 4.3 Trying a script: the simulator

An agent that writes scripts needs to run them. `chibioctl script test`
does this today on the development machine, through
`chibio-script-test`: the whole reactor runtime on the simulator, in
virtual time. A tool `test_script(path, sim_duration, with_std, lib[],
init{}, temp, seed)` would run it on a library script and return its
records, failures, final exports and log lines. Where it runs is a
decision (7.3):

* **On the device**, as a child of `chibio-mcp`, one at a time, at the
  lowest CPU priority (`nice 19`, `SCHED_IDLE`) in `chibio-mcp`'s cgroup
  with a memory limit, with a cap on the simulated time and a wall-clock
  timeout. The control stack runs at real-time priority and is not
  slowed; the web UI, the manager and the datalogger share the core
  with it. Costs 8 MB of disk; how fast a simulated hour runs on the
  BeagleBone has to be measured.
* **Not on the device**: the agent runs `chibioctl script test` on the
  user's computer. Needs the binaries there; nothing on the device.

`chibio-script-test` is not the whole stack: it runs one reactor's
runtime (store, adapters, script host, coordinator) on the simulated HAL
in one process, with a temporary store instead of the datalogger and no
supervisor, manager or web. That is what a script needs to be tried: its
handlers, timers, measurements, pumping and exports against the
simulated culture, in virtual time. What it does not cover is the
interplay with the rest of the stack (joining an experiment, resume
after a reactor restart, the web UI's view of the exports). That needs
the full stack on the simulator (DEVELOPMENT.md, "Running the full
stack"), which should not run on the device next to a live
experiment: it would start a second set of real-time processes on the
one core and need a large part of the RAM. If agents need it, it belongs
on another machine (the user's computer or the build machine), as a
separate step after this proposal.

### 4.4 Using a new script in a running experiment

Not possible, by design: an experiment runs the copies made at its
creation ("create a new experiment to use it", usermanual 4.1), and a
reactor's scripts are fixed when it joins. For the agent this means the
loop is: write, validate, test on the simulator, then use it in the next
experiment. Changing that (adding a script to the current experiment's
copy under a new path and attaching it to a reactor that has joined) is
a change to the experiment and reactor lifecycle, a separate proposal,
not part of this one (7.4).

## 5. Safety and permissions

### 5.1 What already bounds an agent's mistakes

The agent acts only through the manager's API, so every layer of
design.md 10.1 holds for it as for a person in the web UI: the HAL's
interlock, envelope, leases and TTLs; the set-point cap (0–65 °C); range
and type checks of every variable; ownership; the heater only through the
thermostat. A script an agent writes runs under the same runtime limits
as any other (controlscripts.md 7), and only after a person (or the
agent, 5.2) creates an experiment with it.

What these layers do not bound is a wrong but valid choice: a high
thermostat target, a turbidostat target that washes the culture out,
switching off a running thermostat, ending an experiment. Here the user
is the safeguard, through the MCP client's confirmation of tool calls
(5.2). The MCP server adds no limits of its own: a tighter cap, if the
lab wants one, belongs in the backend, for every client.

### 5.2 Confirmation by the client

Every tool carries MCP's annotations (`readOnlyHint`, `destructiveHint`,
`idempotentHint`). MCP clients use them, and their own permission
settings, to decide which calls run without asking. The recommendation for
the lab: reading and the script tools without asking; every tool that
acts on a reactor, an experiment or the system with a confirmation.
This is the client's setting, not something the server enforces.

### 5.3 The safeguard for deleting an experiment

`delete_experiment` asks the user directly, not the agent: through MCP
**elicitation**, the server sends the client a form ("Delete experiment
`2026-12-01_growth`? Type its name to confirm"), which the client shows to
the user; the agent never sees or answers it. If the user does not
confirm, or the client does not support elicitation (it says so when it
connects), the deletion is refused with the message to delete it in the
web UI. Claude Code shows such forms in an interactive session; in
unattended runs nobody answers, so the deletion is refused.

The same mechanism could guard `end_experiment` and `reset_heater_lock`
(7.5).

### 5.4 Authentication

The web UI has no authentication (design.md 1.3: a trusted network). An
MCP endpoint is a different kind of client: it lets software act, at the
speed of software, and an agent may be reached by text from elsewhere
(a pasted document, a web page) that tries to steer it. Proposal:

* A **bearer token**, generated at installation into a file only root can
  read (`/root/chibio/mcp.token`), required in the `Authorization`
  header of every request. Claude Code sends it with
  `claude mcp add --transport http chibio http://chibio:5001/mcp
  --header "Authorization: Bearer …"`.
* The server checks the `Origin` header (the MCP specification requires
  it for HTTP servers, against DNS rebinding from a browser).
* Plain HTTP on the lab network, as the web UI; the token is readable by
  anyone who can sniff the network. TLS is out of scope for now.
* Not reachable from outside the lab: remote MCP connectors (claude.ai)
  would need a public address and OAuth, which this proposal does not
  offer.

### 5.5 The device rules for agents

The lab rules for agents working on the device (heater at most 37 °C,
pumps a few seconds, tubing unconnected) are rules for *test* work, kept
by the skill and by people. An agent operating a real experiment through
MCP follows the experiment's own targets; the MCP server does not tell
the two apart.

## 6. Implementation

* **SDK:** `rmcp`, the official Rust SDK (3.x at the time of writing; to
  be pinned like tarpc), with the features `server`, `macros` and
  `transport-streamable-http-server` (an axum service; axum is already a
  workspace dependency). Tools are declared with its `#[tool]` macros;
  argument schemas come from `schemars`, a new workspace dependency. The
  tools have their own small argument structs, so `chibio-api` gets no
  `JsonSchema` derives.
* **Crate:** `crates/chibio-mcp` (bin), depending on `chibio-api` and
  `chibio-manager` (its clients) only. The unit
  `deploy/chibiosq-mcp.service`; the binary in `CHIBIO_STACK_BINS`.
* **Manager:** `read_script`, `write_script`, `delete_script` (4.2), with
  tests, and their rows in rpc-methods.md.
* **Tests:** on the host against the manager on the simulated stack (as
  `chibioctl`'s tests do): every tool's answer shape, errors passed
  through, the token and `Origin` checks, the deletion refused without
  elicitation and with a wrong name, the script writes (conflict, system
  path, invalid path).
* **Effort:** the server with the tools of section 3 and the resources:
  about three days; the manager's script methods: one day; the script
  test on the device: one to two days with the measurements.
* **Work-package plan:** two packages: the manager's script methods
  (touches `chibio-manager`, design.md, rpc-methods.md: sign-off), then
  `chibio-mcp` (a new crate, the workspace `Cargo.toml`, `deploy/`).
  After the current fix batch.

## 7. Decisions still open

1. The manager extension for scripts (4.2): methods as proposed, with the
   optimistic check by hash?
2. Port and the token (5.4): a token file as proposed, or no
   authentication, like the web UI?
3. The script test (4.3): on the device (8 MB of disk, low priority,
   measured first) or only on the user's computer?
4. New scripts in a running experiment (4.4): leave as is, or a separate
   proposal?
5. Elicitation also for `end_experiment` and `reset_heater_lock`, or only
   for deletion?
6. New dependencies `rmcp` and `schemars`, pinned.
