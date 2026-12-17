# Proposal: an MCP server for Chi.Bio

**Status: proposal, not built.** Nothing here is decided; the open
decisions are listed at the end. It assumes the manager's client API as
it stands on `master` (design.md 3.1, [rpc-methods.md](rpc-methods.md),
"Manager").

An MCP server (Model Context Protocol) lets an AI agent (Claude Code,
Claude Desktop, other MCP clients) observe and operate a Chi.Bio
installation through typed tools, the way a person does through the web
UI or `chibioctl`.

## 1. What an agent would do with it

| Use case | Sensible? | Through |
|---|---|---|
| "How are the reactors doing?": current values, scripts, alerts, health, clock | yes, the main use | `state` |
| Explain what happened: OD, temperature, pump activity over the last hours; why a script switched off; why a reactor faulted | yes | `history`, `records`, `logs`, the scripts' sources |
| Analyse an experiment, current or past: growth rates, dilution, comparison between reactors | yes; the agent computes, the backend only serves data | `history`, `records`, `experiment_state`, `experiment_scripts` |
| Help write or check a control script | yes, offline | the library, `validate_config`, `chibioctl script test` on the dev PC (not over MCP) |
| Set script variables (turbidostat target OD, thermostat target, calibrate events) | yes, with a write mode and the user's confirmation | `set_value` |
| Switch scripts on and off, stop a reactor | yes, same | `activate_script`, `deactivate_script`, `deactivate_all` |
| A manual measurement (OD, temperatures, spectrum) | yes, write mode: it switches LEDs and the laser briefly | `measure` |
| Create and end experiments, add devices | possible; end is final for the experiment | `create_experiment`, `end_experiment`, `add_device` |
| Manual control of pumps, stirrer, LEDs | **not in the first version**, see 4.3 | `manual_set` |
| Delete experiments, raw SQL, reset the heater lock, HAL calls | **no**: irreversible or overriding a safety layer; stays with a person | — |
| Watch an experiment unattended and react (e.g. call a person, adjust a target) | not as an MCP use: an agent is not a control loop. Control belongs in a script; an agent may *propose* one | — |

## 2. Where it lives

| Option | For | Against |
|---|---|---|
| **A. Own binary `chibio-mcp` on the device, stdio, started over ssh** (`ssh chibio /root/chibio/bin/chibio-mcp`) | a client of the manager like `chibioctl`, using the same generated tarpc clients (`AsyncControlClient`, `AsyncReactorsClient`), so it cannot do anything a client can't; authentication is ssh's; no listener, no port; runs only while an agent is connected and ends with the connection; nothing in the stack changes | needs ssh access from wherever the agent runs; about 4–5 MB more on the device's disk |
| B. Inside `chibio-web`, MCP over HTTP (`/mcp`, streamable HTTP, axum is already there) | no new process; any MCP client that speaks HTTP | a new network endpoint with write access and no authentication (the web has none, design.md 1.3); `chibio-web`'s RAM grows for everyone even when no agent is used; web and MCP restart together |
| C. On the dev PC, talking to `chibio-web`'s HTTP API | nothing on the device at all | makes `/api/v2` a second contract that the MCP server depends on; the web API lacks `records` and has `state` only as the full snapshot |
| D. No MCP: the agent runs `ssh chibio chibioctl …` | works today, for agents with a shell (Claude Code) | no typed tools, no read-only mode the agent can't step around, big outputs, nothing for clients without a shell (Claude Desktop) |

**Recommendation: A.** It is the same position as `chibioctl` (design.md
2.1), so the rule "no business logic" holds by construction: every tool
is one or a few manager calls and a reshaping of the answer. The ssh key
is the authentication; a read-only mode is a flag on the command line
in the client's configuration (`chibio-mcp --mode read`), so an agent
cannot switch it on its own. B can be added later in the same crate (rmcp
has an axum service) if a client without ssh is needed; it then needs
an answer to authentication first (4.5).

Cost on the device: one process per connected agent, tokio on one
thread, a few MB RSS while connected and nothing otherwise; the binary is
estimated at 4–5 MB stripped (`chibioctl` with the same clients is 4.1
MB; rmcp and schemars add a few hundred KB). Calls go through the manager's
existing limits (32 in flight per connection), so an agent cannot crowd
out the web UI beyond what a second browser tab does.

The RPC redesign is on `master` now; `chibio-mcp` uses the manager's
generated clients, so a change of the API breaks its build in the same
workspace and is fixed there (no shims).

## 3. Tools and resources (first list)

Answers are compact JSON, shaped for a model's context: units with the
values, no metadata the agent doesn't need (presentation fields such as
`step`, `precision`, `plot` are dropped), long lists cut with a count of
what was left out. `device` is a device ID; `experiment` a folder name,
left out for the current one.

### 3.1 Read tools (every mode)

| Tool | Arguments | Returns | Manager calls |
|---|---|---|---|
| `system_status` | — | current experiment (name, start, notes), clock trust, HAL and process health, the datalogger's state, each present reactor: slot, name, join status, active scripts, alerts | `state(None, "")`, `current_experiment`, `time_status`, `state(dev, "status/")` per reactor |
| `reactor_state` | `device`, `prefix` (default `var/`) | each variable: value, unit, owner, writable, range or choices, description | `state(Some(device), prefix)` |
| `history` | `device`, `variables[]`, `from`, `to` (experiment time or relative, e.g. `-6h`), `points` (default 200, at most 2000), `experiment` | per variable a downsampled series (time, min, mean, max) | `history`, pages joined |
| `records` | `device`, `kinds[]`, `since`, `limit` (default 100), `experiment` | events (script switched off and by whom, manual changes, heater lock, faults) | `records` |
| `logs` | `device`, `script`, `process`, `max_priority` (default 4, warnings), `text`, `since`, `limit` (default 100) | journal lines | `logs` |
| `experiments` | — | every experiment with its state (`complete`, `current`, `half_created`, `half_ended`) | `experiments` |
| `experiment` | `experiment` | metadata, members, their scripts and stored state | `experiment`, `experiment_state` |
| `scripts` | `experiment` (none: the library) | scripts with their exports (name, kind, unit, range, description), `needs`, owned resources | `scripts` or `experiment_scripts(…, false)` |
| `validate_config` | `scripts[]`, `experiment` | errors and warnings of a set of scripts for one reactor | `validate_config` |

### 3.2 Write tools (`--mode operate`)

| Tool | Arguments | Manager calls |
|---|---|---|
| `set_variable` | `device`, `name`, `value` | `set_value` (inputs, bidirectional variables, events such as `od.calibrate`; raw variables are refused by the reactor) |
| `activate_script` / `deactivate_script` | `device`, `script` | the same |
| `stop_reactor` | `device` | `deactivate_all` |
| `measure` | `device`, `kind` (`od`, `temperatures`, `spectrum`, `fp`) and its parameters | `measure` |
| `set_notes`, `set_name` | as the calls | the same |

### 3.3 Experiment tools (`--mode admin`)

`create_experiment`, `add_device`, `end_experiment`, `confirm_time`,
`rescan`, `restart_reactor`, `reset_fault`.

### 3.4 Never exposed

`delete_experiment` (data loss), `query` (raw SQL, read-write, no
safeguards; design.md 7.11), `reset_heater_lock` (overrides the thermal
interlock), the forwarded HAL methods, `manual_set` (see 4.3).

### 3.5 Resources

| URI | Content |
|---|---|
| `chibio://experiments/{folder}/scripts/{path}` | a script of an experiment's copy (`experiment_scripts`, with sources) |
| `chibio://library/{path}` | a script of the library |
| `chibio://docs/usermanual`, `chibio://docs/controlscripts` | the user manual and the script reference, compiled into the binary, so an agent can explain the system without the repository |

Resource subscriptions (live updates through `watch_next`) are left out
of the first version: client support varies, and the read tools answer
the questions above. A `watch` tool (a cursor and a wait of at most
10 s, mapped onto `watch_next`) can follow if agents need to wait for a
change.

## 4. Safety and permissions

### 4.1 What already bounds an agent's mistakes

The agent acts only through the manager's API, so every layer of
design.md 10.1 holds for it as for a person: the HAL's interlock,
envelope, leases and TTLs; the set-point cap (0–65 °C) and the range and
type checks of every variable; ownership (an agent cannot write an
actuator a script owns); the heater only through the thermostat. An
agent cannot do anything that the web UI's controls cannot do.

What these layers do *not* bound is a wrong but valid choice: a
thermostat target of 60 °C, a turbidostat target that washes the
culture out, switching off the thermostat of a running experiment,
ending an experiment. Against those, the proposal relies on the user:

### 4.2 Modes and confirmation

* **Modes** on the command line (`read`, `operate`, `admin`; default
  `read`): the tools of a higher mode are not listed at all in a lower
  one. The mode is set in the MCP client's configuration by the user, not
  by the agent.
* **Tool annotations** (MCP `readOnlyHint`, `destructiveHint`,
  `idempotentHint`): MCP clients use them to ask the user before a call.
  In Claude Code the user's permission settings decide which tools run
  without asking; the recommendation for the lab is to allow the read
  tools and to ask for every write tool.
* **No extra limits in the MCP server.** A tighter limit only for agents
  (say, no target above 40 °C) would be policy outside the backend, the
  fuss CLAUDE.md asks us to avoid, and the agent could still reach the
  same result through `chibioctl` if it has a shell. If the lab wants a
  tighter set-point cap, it belongs in the backend, for everyone.

### 4.3 Manual control

The manual session's dead-man switch (design.md 6.7) assumes a person
watching: the web renews it while the page is open, `chibioctl --hold`
until Ctrl-C. An MCP connection stays open while the client application
runs, whether or not anyone (or the agent) is watching, so renewing a
session for the connection's lifetime would defeat the switch. Options:

1. **No manual control over MCP** (recommended for the first version).
2. A tool `manual_hold(device, name, value, seconds)` with `seconds` at
   most, say, 30: the MCP server renews the session for that long and
   then releases it. This is a timed manual run, which the design
   deliberately does not have (6.7); it would need the user's agreement.

### 4.4 The device rules for agents

The lab rules for agents working on the device (heater at most 37 °C in
tests, pumps a few seconds) are rules for *test* work, enforced by the
skill and by people, not by the software. An agent operating a real
experiment through MCP follows the experiment's own targets. The MCP
server does not try to tell the two apart.

### 4.5 Authentication

With option A, ssh is the authentication and there is no network
endpoint. If option B is added later, `/mcp` must not be served on the
open lab network without authentication, even though the web UI is: an
agent connected from outside the lab (a remote MCP connector) would be a
new kind of client. The choice then is a bearer token in a file on the
device, or binding `/mcp` to localhost and reaching it through an ssh
tunnel (which is option A with more steps). MCP's OAuth flow is out of
proportion for one device.

## 5. Implementation

* **SDK:** `rmcp`, the official Rust SDK (version 3.x at the time of
  writing; to be pinned like tarpc), features `server`, `macros`,
  `transport-io` (stdio); `transport-streamable-http-server` only for
  option B. Tools are declared with its `#[tool]` macros; argument
  schemas come from `schemars`, a new workspace dependency (the
  `chibio-api` types are not touched: the tools have their own small
  argument structs, so no `JsonSchema` derives in the contract crate).
  An alternative, `rust-mcp-sdk`, offers nothing we need over rmcp.
  Writing the protocol by hand (JSON-RPC over stdio, a dozen tools) is
  possible in a few hundred lines but would have to follow MCP's
  revisions alone; not recommended.
* **Crate:** `crates/chibio-mcp` (bin), depending on `chibio-api` and
  `chibio-manager` (its clients) only, like `chibioctl`. Added to
  `CHIBIO_STACK_BINS` so `deploy.sh` copies it.
* **Tests:** on the host against the manager with the simulated stack
  (as `chibioctl`'s tests do): each tool's output shape, the modes (a
  write tool is absent in `read`), the errors passed through
  (`ControlError` kind and message as the tool's error text).
* **Effort:** about two to three days for option A with the tools of
  3.1–3.3 and the resources; option B another day plus the
  authentication.
* **Work-package plan:** an independent package (`rust-wp-mcp`), after
  the current fix batch; it touches no shared contract and no other
  crate besides the workspace `Cargo.toml` and `deploy/env.sh`.

## 6. Decisions for the user

1. Build it at all, or is D (`ssh chibio chibioctl …`) enough for now?
2. Where: A (own binary over ssh, recommended), B (in `chibio-web` over
   HTTP) or C (on the dev PC against `/api/v2`)?
3. Which tools in the first version: the read tools only, or also the
   write tools of 3.2, or also the experiment tools of 3.3?
4. Manual control: none (recommended) or a bounded `manual_hold`?
5. The tools of 3.4 never exposed: agreed?
6. A new dependency, `rmcp` (+ `schemars`), pinned.
