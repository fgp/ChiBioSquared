# ChiBioSquared: control scripts

Everything that controls a culture in ChiBioSquared (the thermostat, the
OD measurement, the turbidostat) is a **Rhai script**
attached to a reactor. This document is the reference of the scripting API
and the guide for writing scripts. The standard scripts are in
[`scripts/std/`](../scripts/std/); they are described in section 10.

Related documents: [design.md](design.md) ("Reactor process",
"Experiments and data", "Time") for the runtime around the scripts,
[hal.md](hal.md) for the hardware layer and its safety mechanisms,
[usermanual.md](usermanual.md) for the user's view, and
[legacy-architecture.md](legacy-architecture.md) for the legacy Python
system (`app.py`) that the standard scripts port.

Rhai itself is documented at <https://rhai.rs/book/>.

---

## 1. Scripts at a glance

* A script is one `.rhai` file. Its **name** is the file's stem
  (`thermostat` for `std/thermostat.rhai`); it must match
  `[a-z][a-z0-9_]{0,31}` and must not be a reserved namespace (section 4).
  The name is also the namespace of the script's variables: the script
  writes its controller variable `target` as `thermostat.target`, so it must be attached
  under the name it uses for itself.
* A reactor **joins** an experiment with a set of scripts, named by path
  in the experiment's copy of the library: when an experiment is created,
  the whole library is copied into its folder (`scripts/`). Later edits
  to the library, and scripts added to it, have no effect on that
  experiment.
* After the join every script is **inactive**: its variables exist (the
  inputs can be set), but it runs nothing and owns nothing.
* While the reactor runs, more scripts of the experiment's copy can be
  **added** (`add_script`, design.md 7.4): checked with the running set
  as at the join, loaded, and inactive like the others after a join; the
  scripts that run go on. From then on the other scripts can read its
  variables. It stays for the rest of the experiment (no removal) and is
  part of every resume.
  The user **activates** and deactivates scripts one by one. Switching a
  controller on or off *is* the activation; the standard scripts have no
  `enabled` input for that.
* A script has two parts:
  * the **top level**: declarations only, run when the script is loaded;
  * **functions**: handlers, which run on events, and helpers.
* A script never waits. A handler does a short piece of work and returns;
  whatever comes later is another handler, started by a timer, an event
  or the result of a measurement (section 9, "continuation-passing style").
* Each loaded script has its own thread; only an active script's thread
  runs handlers. Handlers of one script never overlap; different scripts
  run in parallel and talk through controller variables and named events.
* A handler run is a transaction: all its effects apply together when it
  returns, or not at all (section 3).

```rhai
// A minimal script, attached as `blink`: LED D on for 10 s every minute.
describe(#{ title: "Blink", description: "LED D for 10 s every minute." });
own(["led_d"]);
declare_variable("level", #{ direction: "input", defaultvalue: 0.1, min: 0.0, max: 1.0, label: "Intensity" });
declare_variable("pulses", #{ defaultvalue: 0, record: true, label: "Pulses given" });
persist.pulses = 0;
on(every(60.0), "handle_tick");

fn handle_tick(info) {
    if blink.level > 0.0 { pulse("led_d", blink.level, 10.0); }  // timed by the HAL
    persist.pulses += 1;
    blink.pulses = persist.pulses;
}
```

---

## 2. Declarations (declare_variable, describe, needs)

The top level of a script may contain only the following. It runs when the
script is loaded: for the library listing, for the validation of a
configuration, at the join, and again at every start of the reactor
process.

| Statement | Meaning |
|---|---|
| `describe(#{ title, description, standard })` | what the script is, for the script library (2.2) |
| `needs(["name", ...])` | scripts that must be attached together with this one (2.2) |
| `own(["ns", ...])` | the raw resource namespaces, and the variables of other scripts, that the script controls while it is active (section 4.3) |
| `declare_variable("name", meta)` | declares the variable or event `<script>.<name>` (2.1) |
| `declare_event("name")` | an event `<script>.<name>` that this script emits, with `emit` / `emit_after` or as the `done` event of a timed action (section 3.1) |
| `declare_condition("name")` | an event of this script that other scripts can hold (section 3.6) |
| `on(event, "handler")` | registers a handler for a timer or an event (section 3) |
| `on(lifecycle(check \| enabled \| started), "handler")` | a handler of a lifecycle event (section 3.8); at most one per kind |
| `persist.x = default;` / `state.x = default;` | declares a field of the private memory (section 6) |
| `const NAME = value;` | a constant, visible in all functions (also as `global::NAME`) |
| `fn name(...) { ... }` | a function |

`needs`, `own` and `describe` may be called several times (the lists
accumulate, `describe` overwrites the keys given).

Rules; a violation is a load error, reported with line and column:

* **No `let` at the top level.** A value there would silently not be kept.
  Use `const`, `persist.x` or `state.x`.
* **No hardware, no writes.** Measurements, `emit`, `pump_run`,
  `pulse`, `now()` and writes to device variables are not available while
  loading. Only the declarations above, `log`, `log_warn`, `log_error` and
  `clamp` are.
* Every handler named in `on(..)` must exist and take exactly one
  parameter (`info`).
* Declared names match `[a-z][a-z0-9_]{0,31}` and are unique within the
  script. A name is declared either in `persist` or in `state`, not both.
* `own` accepts only raw resource namespaces (section 4). Owning `led_v`
  requires owning `led_b` and `led_i` as well.
* `needs` takes script names; a script cannot need itself.
* `import` resolves nothing and `eval` is disabled: a script is one file.

### 2.1 `declare_variable(name, meta)`

Declares a variable `<script>.<name>` in the reactor's variable store,
visible to the web UI, `chibioctl` and all scripts of the reactor, or an
event. A variable has a `direction`:

| `direction` | Set by | Typical use | Examples |
|---|---|---|---|
| `"output"` (the default) | the script that declares it | results, status | `od.value`, `thermostat.thermalized` |
| `"input"` | the user (web UI, `chibioctl reactor <dev> set`); for every script it is read-only | settings | `turbidostat.volume`, `chemostat.stir_level` |
| `"bidirectional"` | the user and every script of the reactor | set-points that scripts may change too | `thermostat.target`, `chemostat.pump1_rate` |

* A declaration with `type: "event"` is not a variable but an **event** of the
  script that the user triggers: the web UI shows a button,
  `chibioctl reactor M0 set od.calibrate true` does the same. Scripts
  subscribe to it as to any other event (section 3.1). It can only be
  triggered while its script is active. Only `label`, `group`,
  `description` and `advanced` go with it:

  ```rhai
  declare_variable("calibrate", #{ type: "event", label: "Calibrate" });
  on(event("od.calibrate"), "handle_calibrate");
  ```

**Reading and writing it.** A controller variable is not a Rhai variable:
it lives in the reactor's variable store, and a script reaches it by its
full name `<script>.<name>` — its own as well as another script's. Within
the script that declares it that is plain assignment, as to a local:

```rhai
declare_variable("value", #{ defaultvalue: 0.0, unit: "OD" });
// ... in a handler:
od.value = x;                      // write
let e = od.value - od.zero;        // read
```

There is no setter call and no special prefix for a script's own
variables: the namespace *is* the script's name, so `od.value` means the
variable `value` of the script `od`, written the same way inside `od` and
in any other script. Section 10 has the whole namespace table — the other
scripts' variables, the device's `hw.*`, and what each `direction` allows a
script to write.

A write within a handler is **not** applied at once: the run is a
transaction, and its writes take effect together when it returns (section
3.4). Reading the variable again in the same run gives what that run
wrote; other scripts see it only once the run has returned. A write the
variable's `direction` does not allow is an error of that run, not a
silent no-op.

There are no per-run initial values. A variable starts at its `default`
(or, after a restart, at its saved value); the user sets inputs while the
script is inactive or active, and the script reads the current value each
time it needs it. The manager may set some inputs right after a reactor's
first start, as the user would: the installation's system defaults
(docs/design.md 7.13).

`meta` is a map with these keys; an unknown key is a load error.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `type` | `"variable"` or `"event"` | `"variable"` | a variable, or an event that the user triggers (see above) |
| `defaultvalue` | float, int, bool or string | **required** (except for an event) | the initial value; it also fixes the variable's type |
| `unit` | string | none | display unit (`"°C"`, `"s"`, `"OD"`); also used in range error messages |
| `min`, `max` | number | none | inclusive range, numbers only; enforced on every write |
| `direction` | `"input"`, `"output"` or `"bidirectional"` | `"output"` | who sets the variable, see above |
| `record` | bool | `false` | the variable gets a history (section 5.4, "Recording"). The user can record a variable declared `false`, but never un-record one declared `true` (design.md 7.14) |
| `persist` | bool | `true` | with `false` an output or bidirectional variable goes back to its default when its script is switched off, and an input after a restart of the reactor process (section 6) |
| `role` | string | none | only `"temperature_setpoint"`: the variable must be a float, and its range and default are clamped into the set-point cap (0 to 65 °C, hard-coded). A write above the cap is rejected, from scripts and from the API alike |
| `description` | string | none | a sentence for the UI |
| `label` | string | none | short display name ("OD target"); the UI falls back to the variable's name |
| `group` | string | none | grouping within the script's panel ("Pumps", "FP 1") |
| `advanced` | bool | `false` | kept out of the main controls (gains, counters) |
| `choices` | array of strings or ints | none | the allowed values, of the same type as `default`, which must be one of them. **Enforced** on every write; the UI shows a selector |
| `step` | number > 0 | none | step of a numeric input, numbers only |
| `precision` | int 0..9 | none | decimals shown, numbers only |
| `plot` | string | none | the Dashboard chart that shows the variable (`"OD"`, `"Pumps"`), numbers only. Variables of the same chart should have the same unit. Only variables with `record: true` are plotted, from their history. The charts `"Temperature"` and `"Heater"` show the device's own values; a script can add its set-point |
| `range` | `[lo, hi]`, numbers, `lo < hi` | none | the y range that the variable's chart always shows (`[0, 1]` for a probability); values outside widen it. Without one the chart scales to the data. Numbers only. Not `min`/`max`, which limit writes |
| `overview` | bool | `false` | one of the few values that sum up the reactor: shown on the Overview page and at the top of the Dashboard |

`label`, `group`, `advanced`, `step`, `precision`, `plot`, `range` and `overview` do
not affect the runtime; they exist so that the web UI can build a script's controls from
its declarations alone. The UI holds no knowledge of a particular script.
The standard scripts give every controller variable a `label` and a `group`.

### 2.2 `describe`, `needs` and the script library

* `describe(#{ title: "Chemostat", description: "...", standard: true })`: the
  display title (default: the script's name), a sentence about the script,
  and whether it is preselected for a new reactor. All keys are optional.
* `needs(["chemostat"])`: scripts that must be attached with this
  one. A script declares the scripts whose variables or events it uses:
  a namespace is known to a script only if a script of that name is in the
  set, so `chemostat.pump1_rate` is an error without it. `needs` does
  not order or activate anything.

**The library** is every `*.rhai` file under two script directories (the
supervisor's options, passed on to the manager, which lists the library
and copies it into each new experiment): the system script directory (the shipped scripts; optional,
`--system-script-dir` or `CHIBIO_SYSTEM_SCRIPT_DIR`) and the user's
(`--script-dir`, default `<data-dir>/scripts`), up to three directory
levels, hidden files skipped. A library path is looked up in the system
directory first; a user file with the path of a system file is not listed
and never used (nor copied into an experiment). Each file is loaded alone
and without side effects. An entry carries the path, title, description,
`standard`, `needs`, the owned resources, and the controller variables with
their full metadata. A file that does not load is listed with its error.
The standard scripts come first, the rest by path.

**Validation.** The configuration of a join (a list of scripts, each a
name and a path in the experiment's copy of the library; there is no
inline source) is checked before anything is attached; the same check is
available on its own as a dry run, for the current experiment. A copied
file that is missing or no longer matches the hash recorded when the
experiment was created refuses the join.

| Finding | Kind |
|---|---|
| no scripts; a name used twice | error |
| a script that cannot be read or does not load (syntax, top-level rules, invalid name); a library path that is absolute or contains `..` | error |
| a `needs` entry that is not in the set | error |
| `on(event("<s>.<name>"), ..)` for a script `s` in the set that declares no such event (with `declare_event`, `declare_condition` or a `declare_variable` of type `"event"`); `on(expired("<s>.<name>"), ..)` where `name` is not a condition of `s` | error |
| two or more scripts own the same resource | warning: only one of them can be active at a time |

A join with errors is refused. Ownership conflicts are warnings because
ownership is taken at the activation, not at the join; a script and one it
`needs` are not reported, since they take turns by design.

---

## 3. Events and handlers

A script runs only in **handlers**: functions with the parameter `info`
(3.2), and after it those for the arguments that come with the event,
registered with `on(<event>, "<handler>")`.

```rhai
on(every(60.0), "handle_tick");                  // top level: a repeating timer
on(event("chemostat.settled"), "handle_settled"); // top level: a named event
on(lifecycle("check"), "check_calibrated");        // top level: may refuse the switch-on
on(lifecycle("started"), "handle_started");        // top level: each time the script starts running

fn handle_started(info) {
    on(after(10.0), "handle_warmed_up");         // in a handler: a one-shot
}
```

By convention a handler is called `handle_<what has happened>`
(`handle_tick`, `handle_settled`, `handle_pumped_out`), so that handlers
stand out from helpers. The runtime does not enforce this.

### 3.1 Event sources

| Form | Where | Meaning |
|---|---|---|
| `on(every(p), h)` | top level only | `h` runs every `p` seconds, `p` ≥ 1.0. The first run is due at once when the script is activated; later runs are due at `t0 + k·p`, `t0` being the activation time |
| `on(every(p), h, #{ clear_events: true })` | top level only | the same, but before each run whatever the script still has to do is dropped (section 3.7) |
| `on(after(d), h)`, `on(after(d), h, args..)` | inside a handler | a one-shot `d` seconds after the start of the run, scheduled when the run returns. This is how a sequence continues after a wait |
| `on(event("<script>.<name>"), h)` | top level only | `h` runs once for every occurrence of the named event. The full name is required. Any script of the reactor may subscribe to any script's events, including its own; subscribing to a script that is not attached is allowed (the handler never runs) |
| `on(updated("<variable>"), h)` | top level only | `h(info, value)` runs after every write of the variable, whoever writes it (a script, the user, the runtime) and also if the value stays the same. The full name (`hw.temp.ir`, `od.value`; section 4) of an existing variable is expected. A script that writes several variables in one run causes one event each; a failed run causes none |
| `on(released("<name>"), h)` | top level only | `h` runs when a condition of this script is released (section 3.6) |
| `on(expired("<script>.<name>"), h)` | top level only | `h` runs when this script's hold of a condition runs out (section 3.6) |
| `on(lifecycle("check"), h)`, `on(lifecycle("enabled"), h)`, `on(lifecycle("started"), h)` | top level only | the script's lifecycle events (section 3.8) |

A one-shot is never declared at the top level (`on(after(..))` there is
an error): it would be re-armed or lost when the reactor restarts. A
sequence that starts when the script starts begins in
`on(lifecycle("started"), ..)`.

Named events come from three places:

| Origin | Call | Time of the event |
|---|---|---|
| a script | `emit("name")`, `emit("name", args..)` | the start of the run |
| a script | `emit_after(d, "name")`, `emit_after(d, "name", args..)`, 0 ≤ `d` ≤ 86 400 | the start of the run plus `d` |
| the end of a timed action | `pump_run(.., #{ done: "name" })`, `pulse(.., #{ done: "name" })`, with `args: [..]` if wanted (section 5) | when the HAL stopped the action |
| the user | the button of an event declared with `declare_variable("name", #{ type: "event" })` (section 2.1) | when it is pressed |

In all cases the event is called `<script>.<name>` after the script that
made the call or the declaration. `name` matches `[a-z][a-z0-9_]{0,31}`; `failed` and
`stopped` are reserved. `emit` and `emit_after` are available in handlers
only.

**Events are declared.** A script declares each event it emits, and each
`done` event of its timed actions, at the top level:

```rhai
declare_event("pumped_out");      // a plain event
declare_condition("settled");     // an event that others can hold (section 3.6)
```

Emitting an undeclared name, or naming one as `done`, is an error of
that run. A name is declared once: as an event, a condition or an event
event (`declare_variable("name", #{ type: "event" })`, the user's buttons; those are
visible in the UI, declared events are not). Subscriptions are checked
at the join: `on(event("<s>.<name>"), ..)` for a script `s` in the set
that declares no such event is an error (section 2.2), so a typo does not
leave a handler that never runs. Scripts that are not in the set may
still be subscribed to. There is no way to cancel a single event or one-shot; a timer can drop
all of them (section 3.7).

**Events can carry arguments**, and so can one-shots: the handler gets them
after `info`.

```rhai
emit("dosed", 30.0, 4);
fn handle_dosed(info, seconds, dose) { log(`dose ${dose}: ${seconds} s`); }
```

* At most 4 arguments of plain data, as in `persist` (section 6): numbers,
  bools, strings, `()`, arrays and maps of those. They are a snapshot from the time of the call, and every subscriber gets
  its own copy.
* A handler may take fewer arguments than it is sent (it gets the first
  ones) or more (those are `()`).
* They wait with the event in the reactor's memory; a restart of the
  reactor process loses both (section 3.3).

The standard scripts' events carry none: what happened is read from
controller variables. Those are the current values, not a snapshot.

Events are scoped to one reactor, and they are not written to the
experiment's records.

### 3.2 The argument `info`

Always:

| Field | Type | Meaning |
|---|---|---|
| `info.handler` | string | the handler's name |
| `info.time` | float | when it happened, in experiment time (s): when the timer or one-shot was due, the event occurred or the measurement ended. `now() - info.time` is the delay |

For timers and one-shots (`every`, `after`):

| Field | Type | Meaning |
|---|---|---|
| `info.scheduled` | float | the due time (the same as `info.time`) |
| `info.dt` | float | seconds since the previous run of this handler started; 0.0 on its first run. Includes time during which the script was inactive, the reactor was paused or the process was down |
| `info.missed` | int | due times of an `every` timer that were skipped since the previous run |
| `info.first` | bool | this handler has never run before in this experiment |

For a named event:

| Field | Type | Meaning |
|---|---|---|
| `info.event` | string | the full name, e.g. `"chemostat.settled"` |
| `info.source` | string | the emitting script |

For a measurement (section 5.2; the result is the next argument):

| Field | Type | Meaning |
|---|---|---|
| `info.error` | string or `()` | `()`, or what failed |

For the handlers of lifecycle events (section 3.8), `info` has the timer
fields with `dt` 0 and `missed` 0.

### 3.3 Timing rules

* All times are **experiment time**: seconds since the reactor joined the
  experiment, continuous across restarts ([design.md](design.md), "Time").
  `now()` returns it. It stands still during a run: like a run's effects
  (section 3.4), its time is one point, the start of the run.
* **One queue per script.** Timers, one-shots, delivered events and
  results of measurements of a script wait in one queue and run in the order of their times (ties: the
  order of declaration, then of scheduling). A handler is never
  interrupted; whatever becomes due during a run waits.
* **Timers coalesce, events do not.** An `every` timer that is late (the
  script was busy, the reactor was paused, the process was down) runs
  **once**; `info.missed` says how many due times were skipped, and the next
  due time is the next point of the `t0 + k·p` grid after now. A named
  event is a discrete fact: each one runs each subscribed handler once.
* **A timer with `clear_events` goes first**: when it is due, what waits in the
  script's queue is dropped, not run (section 3.7).
* **Late runs.** A one-shot or event whose time has passed runs as soon as
  the script is free. `info.scheduled` (or `info.time`) keeps the intended
  time, `now()` is the real one. Use `now()` for decisions about the
  present.
* **Inactive scripts receive nothing.** An event for an inactive
  script is dropped. At a deactivation the script's pending one-shots,
  queued events and measurements are dropped too, so a freshly activated script never sees
  anything stale.
* **Re-activation.** Timers start afresh (`every` handlers due at once,
  after `lifecycle("started")`, section 3.8).
  `info.dt` covers the inactive time, `info.missed` is 0, and `info.first` is
  true only if the handler has never run in this experiment.
* **Pause** (the device is faulted or absent, or the HAL is down): no new
  handler run starts; a run in progress finishes. Timers, one-shots,
  queued events and results of measurements are kept and experiment time goes on. When the pause ends,
  each due timer runs once (`info.missed`, `info.dt`), and due one-shots and
  events run, late.
* **Restart of the reactor process:** the timers of the active scripts
  are part of the checkpoint (section 6.2) and keep their schedule; a
  timer that became due in the meantime runs once. Pending one-shots
  and queued events live only in the reactor's memory and are **lost**;
  `lifecycle("started")` runs first (section 3.8), so a script restarts
  its chains there. After a reboot or a crash of the datalogger the state rolls back to
  the last commit anyway, so scripts must cope with lost links
  regardless (section 3.5).
  Completions of timed actions that were in flight are **not** delivered
  after a restart either (the HAL still stops the actions on time), and
  neither are the results of measurements.
* **No count limit:** pending one-shots and queued events are not
  counted. A script that piles them up without bound fills the memory of
  its reactor process: over its limit (32 MiB by default, set by the
  supervisor) the process is killed and restarted, which loses them all
  (and a script that does it again restarts again).

### 3.4 A run's effects apply when it returns

A handler run is a transaction. Its **effects** are

* writes to device variables (raw outputs and the script's controller variables),
* changes to `persist` and `state`,
* one-shots scheduled with `on(after(..))`,
* events from `emit` / `emit_after`,
* timed actions from `pump_run` / `pulse`,
* measurements started with `measure`,
* `hold` and `release` (section 3.6),
* `deactivate()`.

They take effect **together, when the handler returns normally**, in this
order: memory and variable writes (all outputs change in one step),
one-shots and events, then the timed actions in call order, then
the measurements, then a self-deactivation (no measurement is started in a
run that deactivates the script). A run that ends with an error (a
`throw`, the time limit, a deactivation in the middle) has **no effects at all**. Only log messages are written at once.

The history of recorded variables follows from this: after each run the
script's thread sends what changed and marks a consistent state (a
checkpoint), and each checkpoint gives the recorded variables that changed
one history row (section 5.4). A failed run changes nothing, so it adds
nothing to the history.

Consequences:

* Within a run, reading a variable the run has written returns the new
  value. Other scripts and the hardware see it only after the return.
* Writes are checked at the line of the write (section 4), so an error
  points at its cause, but the value reaches the hardware at the end.
* **A measurement comes after the run's writes**, wherever in the handler
  the call is: `hw.stir.level = 0.0;` and a `measure` in the same handler
  measure with the stirrer just switched off. (To let the liquid settle,
  `measure` in a later handler.)
* Something that must happen even though a step failed is done with
  `try`/`catch` and a normal return, not by writing and then throwing.

### 3.5 Every event chain starts at a timer and is finite

A script must not depend on a chain of one-shots and events to keep itself
running. Links can be lost: a failed run consumes its event without a
retry, a full queue drops events, a restart of the reactor process loses
the pending one-shots and queued events, the holds, and the completions of
actions and the results of measurements in flight. Therefore something periodic
(`on(every(..))`) starts each chain, the chain ends, and the next tick
brings the script back to normal operation whatever happened to the
previous chain. The chemostat starts at its tick, once a minute; if pump 2's
completion is lost, the culture is not stirred until the next minute.

---

### 3.6 Conditions

A **condition** is an event that other scripts can hold, and whose owner is
told when nobody holds it any more. It coordinates scripts that don't know
each other. Here the stirrer pauses until everyone has measured:

```rhai
// stirring.rhai
declare_condition("settled");                            // top level
on(released("settled"), "handle_measured");              // top level

fn handle_settled(info)  { emit("settled"); }            // the stirrer has been off for 5 s
fn handle_measured(info) { hw.stir.level = stirring.level; }
```

```rhai
// density.rhai
on(event("stirring.settled"), "handle_settled");         // top level

fn handle_settled(info) {
    hold("stirring.settled", 10.0);                      // at most 10 s
    measure(#{ od: 4 }, "handle_od");
}
fn handle_od(info, result) {
    release("stirring.settled");
    // ...
}
```

* **Declaration.** `declare_condition("name")` at the top level of the owner, with at
  least one `on(released("name"), ..)`; either without the other is a load
  error. Only the owner emits it (`emit` or `emit_after`), and only the owner
  can react to its release.
* **Release.** The condition is released once every handler subscribed to the
  event has run and no script holds it. If nobody holds it, that is at once.
* **`hold("<script>.<name>", seconds)`** is possible in a handler of that
  event. The deadline counts from the start of the run. It is always kept:
  then the hold *expires*, i.e. is dropped. What the script is doing is not
  interrupted. While a script holds a condition, it can call `hold` in any of
  its handlers to set a new deadline.
* **`on(expired("<script>.<name>"), ..)`** at the top level of the holder runs
  a handler when a hold of this script expires, so that it can, for
  example, ignore the result of a measurement that was too slow. Like
  any event it waits while the script is busy or paused. Without it, an expired
  hold is a warning in the script's log.
* **`release("<script>.<name>")`** ends the script's hold early, in any
  handler. Without a hold it does nothing.
* **`is_held("<name>")`**, in the owner, is true while its condition is emitted
  and not released yet, at the start of the run: somebody holds it, or has not
  handled the event yet.
* A script has one hold per condition. `hold` and `release` are effects of
  the run (section 3.4): a handler that fails neither holds nor releases.
* A holder's deactivation ends its holds. The owner's deactivation ends the
  condition; its release is then not reported.
* Emitting a condition that has not been released yet is an error.
* A release that its owner has not handled yet when it emits the condition
  again (after a pause) is dropped.
* A restart of the reactor process drops all holds, because what they were
  waiting for may be lost too; the condition is released at once.
* Holds run out during a pause as well.

### 3.7 Starting afresh: `clear_events`

```rhai
on(every(60.0), "handle_tick", #{ clear_events: true });
```

A script that does the same sequence of steps in every period (section 9.4)
usually wants nothing to do with what is left of the previous one. This
happens after a pause: the steps that are overdue would run, late, and then
the timer as well, so that two sequences overlap. With `clear_events`, when
the timer is due, the runtime first drops

* the script's pending one-shots and queued events, even if they are older than
  the timer's due time and would have run before it,
* its measurements in flight, and results that have not been handled, and
* the `done` events of its timed actions in flight (the actions themselves go
  on),

and then runs the handler. If the pause ends before the timer is due, the
steps run late as usual.

* Other timers (`every`) of the script are not affected, nor are the events
  that it has emitted for other scripts.
* A handler that is running is not interrupted.
* All events of the script are dropped, whoever caused them, also presses of a button
  (section 2.1). Don't use it in a script that must not lose them.
* **The handler must not rely on anything it may have dropped.** Whatever
  was waiting in the queue may be gone: one-shots, `released` and `updated`
  events, named events, results of measurements. A flag that one of those
  handlers would have cleared may still be set. So the handler decides from
  the present state alone: `is_held(..)` for conditions, the current values
  of variables instead of their `updated` events, and its own flags checked
  against both. Example: a condition released just before the timer, whose
  `released` event was still queued, is dropped; the handler sees that
  nobody holds it any more (`std/chemostat.rhai`: `state.stop` and
  `stirring`; the level from `stir_override`'s current value).
  This works because the runtime drops before the handler's `is_held` sees
  the conditions, and a release takes the condition out of `is_held` and
  queues its `released` event in one step: a release whose event was
  dropped is not held any more for the handler, and one that comes later
  is handled after it.
* Conditions and their holds are left alone: their release, if it has not
  happened yet, is still reported. If the sequence emits a condition, the
  handler must therefore check that it is not held any more, usually by
  skipping the period:

  ```rhai
  fn handle_tick(info) {
      if is_held("settled") { return; }   // somebody is still measuring
      ..
  }
  ```

  The old sequence then continues when the condition is released.
* Apart from that, a sequence must fit into the period: whatever is left of it is cut off.

### 3.8 Lifecycle events

```rhai
on(lifecycle("check"), "check_calibrated");   // may refuse the switch-on
on(lifecycle("enabled"), "handle_enabled");   // once per switch-on
on(lifecycle("started"), "handle_started");   // each time the script starts running
```

A script can handle three steps of its own life, each with at most one
handler:

| Event | When | What the handler may do |
|---|---|---|
| `check` | at a switch-on only (by the user), first | only read: variables, `now()`. Hardware calls, writes, `emit`, `on` and changes to `persist` / `state` are errors. A throw refuses the switch-on with the thrown message, and nothing changes |
| `enabled` | once per switch-on, after `check`, once the script owns its resources | everything a handler may do. An error refuses the switch-on like a refusing `check`: the run's effects are discarded, the resources released, the script stays off |
| `started` | every time the script starts running: after `enabled` at a switch-on, and alone each time the reactor process resumes the script after a restart | everything a handler may do; an error is a failed run as any other (the script stays on) |

The order is always `check` → `enabled` → `started`, and they run at once,
before any timer, one-shot or event of the script (events that arrive
meanwhile wait). `enabled` runs while the switch-on is in progress, also
when the reactor is paused; a `started` that falls into a pause (the
device is not ready) runs when the pause ends, before anything else.

**When a switch-on counts.** A switch-on counts once `check` and `enabled`
have run and the script's state with the script switched on (`run/active`)
is committed by the datalogger. If the reactor crashes before, the script
comes back off, and a new switch-on runs `check` and `enabled` again.
Joining an experiment switches no script on: every script starts
inactive, and the user switches them on ([design.md](design.md),
"Lifecycle of experiments and scripts").

So "exactly once" holds for what is recorded: the effects on `persist`,
`state`, variables and events of `enabled` are kept once or not at all.
**Hardware actions in `enabled`** (a pump run, a pulse) may happen again
when a switch-on is repeated after a crash; an `enabled` handler must
allow that (dose by setting levels and targets rather than by counting
pulses).

## 4. Device variables

A reactor has one store of typed variables named `<namespace>.<name>`;
those of the device are `hw.<group>.<name>`.
Scripts read and write them directly, in handlers and in helper functions:

```rhai
let e = thermostat.target - hw.temp.ir;   // read
hw.heater.duty = 0.3;                     // write (the script must own "heater")
od.value = x;                          // write a controller variable of this script
let x = hw["led_a"].level;             // index form, for computed names
```

A local variable with the name of a namespace (`let hw = ..;`) shadows the
namespace in its scope. Give locals other names, or read the namespace
before the local is declared.

### 4.1 Namespaces

| Namespace | Content | Written by |
|---|---|---|
| `hw.heater`, `hw.stir`, `hw.uv`, `hw.laser`, `hw.led_a` … `hw.led_i`, `hw.led_v`, `hw.pump1` … `hw.pump4` | raw actuator resources | the owning script, or a manual-control session, or nobody |
| `hw.temp` | temperature sensors | the runtime |
| `hw.id`, `hw.slot`, … | device information | the runtime |
| `<script>` | the controller variables of each attached script | depends on the `direction` (section 2.1) |
| `persist`, `state` | the running script's private memory (section 6) | the script |

Reserved names, not usable as script names: `hw`, `persist`, `state`, `info`,
`manual`, `runtime`, `hal`, `global`, `experiment`, and `system` and
`datalogger` (sources of the stack's own records).

Every script can **read** every variable of the reactor: the sensors, the
raw outputs of other scripts (a script can see that the stirrer is on from `hw.stir.level`), and the
controller variables of the other attached scripts.

### 4.2 Raw variables

Raw variables hold the *desired* state of the hardware. The runtime keeps
the hardware matching them while their owner is healthy; the legacy
equivalents are given for orientation.

| Variable | Range, default | Recorded | Behaviour and legacy meaning |
|---|---|---|---|
| `hw.heater.duty` | [0, 1], 0 | yes | heater PWM duty (legacy `Heat.target`). Applied with a HAL time-to-live and refreshed while the owner is healthy, so a dead script cannot leave the heater on. The HAL's thermal interlock applies on top ([hal.md](hal.md), "Thermal interlock") |
| `hw.stir.level` | [0, 1], 0 | yes | stirrer level (legacy `Stir.target`). From standstill the HAL runs the legacy spin-up sequence. Use **0.5**, the legacy default |
| `hw.uv.level` | [0, 1], 0 | no | UV LED (legacy `UV.target`); applied with a time-to-live like the heater |
| `hw.laser.level` | [0, 1], 0 | no | the 650 nm laser outside measurements (legacy `LASER650.target`) |
| `hw.led_a.level` … `hw.led_i.level` | [0, 1], 0 | no | LEDs A to I (legacy `LEDA.target` …) |
| `hw.led_v.level` | [0, 1], 0 | no | virtual white LED (legacy `LEDV`): LED B gets `min(1, hw.led_b.level + hw.led_v.level × hw.led_v.scale)`, LED I gets `min(1, hw.led_i.level + hw.led_v.level)` |
| `hw.led_v.scale` | [0, 1], 0.4 | no | blue share of the virtual white LED (legacy `ScaleFactor`) |
| `hw.pump1.dir` … `hw.pump4.dir` | −1, 0 or 1; 0 | no | 1 runs the pump forward, −1 in reverse, until it is set to 0. For a dose use `pump_run` (section 5.3) instead |

The pumps' are ints, all others floats; an int is accepted and converted.
The upper limits of `hw.heater.duty` and `hw.stir.level` follow the HAL's safety
limits ([hal.md](hal.md), "Safety limits and actuator envelope"); the
values above are the defaults. Raw variables are saved in checkpoints and
re-applied after a restart of the reactor process and after a power loss
of the reactor board.

"Recorded" means `record: true`: the variable gets a history (section
5.4, "Recording"). The differences between this table and what legacy logged are
listed in [todos.md](todos.md), "Compare legacy and rewrite side by side before cutover".

### 4.3 Ownership

* `own(["heater", "pump1"])` names the resources a script controls. Owning
  a namespace means owning all its variables.
* Ownership is held **only while the script is active** and is exclusive
  among active scripts. A conflict refuses the *activation* with an error
  that names the owner. A manual-control session yields its resources to a
  script that is activated.
* When ownership of a namespace changes hands (activation, deactivation,
  end of the experiment), its output values go back to their defaults: an
  activated script starts from "everything off", and a deactivated
  script's outputs are switched off. A failed run changes nothing here. The configuration values
  (`hw.led_v.scale`) are kept.
* Writing a raw variable of a namespace the script does not own is an
  error.
* For each owner the runtime holds a HAL lease on its resources and renews
  it, together with the heater and UV time-to-live and the pump repeats,
  only while the script is healthy (section 7). The outputs of a script
  that hangs, or whose process dies, therefore go off by themselves
  ([hal.md](hal.md), "Leases and TTLs").

**Variables of other scripts.** A script that sets variables of another one
names them in `own` too, e.g. the turbidostat
`own(["chemostat.pump1_rate", "chemostat.pump2_rate"])`. They must be
`bidirectional`, and the other script must be in the set (`needs`).

* Here too there is one owner at a time; the activation of a second one is refused.
* While the script is active, only it and the script that declares the
  variable may write it. A write of another script is an error, one through
  the API is refused, and the UI shows the value as read-only.
* When the script is switched off, the variable goes back to the value that
  it had when it was switched on, also after a restart of the reactor
  process in between. (The variable keeps its value when the script is switched on.)
* Bidirectional variables that nobody owns may be written by everybody.

### 4.4 Sensors, calibration, device information

| Variable | Type | Recorded | Meaning |
|---|---|---|---|
| `hw.temp.internal` | float, °C | yes | thermometer on the reactor board |
| `hw.temp.external` | float, °C | yes | thermometer on the control board, one for all reactors (docs/hal.md 1.2); it says nothing about the reactor, the medium or the room |
| `hw.temp.ir` | float, °C | yes | IR thermometer aimed at the culture; the temperature the thermostat regulates |
| `hw.id` | string | no | the device ID |
| `hw.slot` | string | no | `"M0"` … `"M7"`; changes if the reactor is moved to another port |
| `hw.led_version` | int | no | LED board version |
| `hw.boot_epoch` | int | no | counts the re-initialisations of the reactor's chips (power losses) |

All of these are read-only for scripts. The temperatures change only when
they are measured: by a script's measurement of the temperatures (the
thermostat measures every 30 s, `legacy_control` in its cycle) or by a
manual measurement; nothing samples them periodically. A reactor with no
script that measures them shows no temperature (the value is null until
the first measurement, and records a gap rather than a default). Reading
`hw.temp.internal`, `hw.temp.external` or `hw.temp.ir` before its first successful
measurement is a script error; a sensor that fails later keeps its last value
(measuring the temperatures reports a missing reading as `()`).

The OD zero is not a device variable: it is measured per experiment by the
`od` script and declared as `od.zero` (section 10).

### 4.5 Checked writes

Every write is checked when it is made and fails with an ordinary script
error that names the variable:

| Check | Example message |
|---|---|
| the variable exists | `unknown variable 'hw.temp.irr'` |
| the script may write it | `'hw.heater.duty' is not owned by this script (owner: none)`; `'turbidostat.volume' is an input and read-only for scripts`; `'hw.temp.ir' is a sensor` |
| type | a float variable takes floats and ints, an int variable ints and integral floats; anything else is a type error |
| range and `choices` | `'hw.heater.duty' = 3: must be between 0 and 1` |
| finite | NaN and infinities are rejected |

Only numbers, bools and strings can be stored in device variables. Arrays
and maps belong in `persist` / `state`.

---

## 5. Native functions

Available in handlers and in the helpers they call. None of them waits.

### 5.1 Time and control

| Function | Returns | Notes |
|---|---|---|
| `now()` | float | experiment time at the start of this run, in seconds: the experiment's (not the reactor's: 0 at the experiment's creation, so a reactor added later starts at the current time), on the boot clock; it continues exactly across a restart of the reactor process, and across a reboot from the experiment's newest stored time (the controller's downtime is not counted) |
| `clamp(x, lo, hi)` | float | `x` limited to [`lo`, `hi`]; requires `lo` ≤ `hi` |
| `deactivate()` | `()` | the script switches itself off: after this run's effects have been applied, it is deactivated as if by the user |
| `emit(name)`, `emit(name, args..)`, `emit_after(d, name)`, `emit_after(d, name, args..)` | `()` | section 3.1 |
| `on(after(d), handler)`, `on(after(d), handler, args..)` | `()` | section 3.1 |
| `hold(condition, seconds)`, `release(condition)` | `()` | section 3.6 |

There is **no `sleep`**; calling it is an error that points to
`on(after(..))`. Rhai's `timestamp()` is not available either: scripts get
time only from `now()`. There is no wall clock and no clock trust in a
script: wall times are added to the records by the datalogger.

### 5.2 Measurements

`measure(request, handler)` starts a measurement when the run returns
(section 3.4) and, when it has ended, calls the handler, a function of this
script with two parameters, `info` and the result:

```rhai
fn handle_settled(info) {
    measure(#{
        od: 4,
        temperatures: true,
        fp: #{ fp1: #{ led: "LEDB", bands: ["CLEAR", "nm510"], gain: 10 } },
    }, "handle_measured");
}

fn handle_measured(info, result) {
    if info.error != () { log_error("measurement failed: " + info.error); return; }
    let readings = result.od;                 // [61234.0, 61198.0, 61240.0, 61187.0]
    let t = result.temperatures.ir;           // 36.9
    let counts = result.fp.fp1;               // [5678.0, 1234.0]
}
```

The request has these parts, all optional, at least one:

| Part of the request | In the result | Meaning |
|---|---|---|
| `od: n` | `od`: array of float | `n` (1 to 16) raw laser readings, 0.25 s apart, each: laser at 0.5, band `CLEAR`, gain 1, 255 integration steps, all other lights off (the legacy `MeasureOD` protocol) |
| `temperatures: true` | `temperatures`: `#{ internal, external, ir, ir_glitch }` | a fresh reading of the thermometers. A sensor that did not answer is `()`. `ir_glitch` is true when the HAL's glitch filter replaced an IR reading above 100 °C by the previous value. Also updates `hw.temp.*` |
| `fp: #{ name: #{ led, bands, gain, level }, .. }` | `fp.<name>`: array of float | legacy `MeasureFP`, any number of them under names of your choice: `led` (`"LEDA"` … `"LEDI"`, `"LASER650"`) at `level` in [0, 1] (optional, default 0.1), `bands`: 1 to 3, `gain`: the AS7341 gain index 0 to 10, 255 steps. The counts, in the order of `bands`. (Legacy divides the emission bands by a base band, usually `CLEAR`; the scripts do that) |
| `spectra: #{ name: #{ bands, gain, steps, light }, .. }` | `spectra.<name>`: counts by band, `#{ nm510: 1234, CLEAR: 5678 }` | readings of the spectrometer. `bands`: array of `"nm410"`, `"nm440"`, `"nm470"`, `"nm510"`, `"nm550"`, `"nm583"`, `"nm620"`, `"nm670"`, `"CLEAR"`, `"NIR"`, `"DARK"`; `steps`: integration steps, up to 255. `light` (optional) maps outputs to levels, `#{ LEDD: 0.1 }`: all other lights are switched off for the reading and restored afterwards. Without it, whatever light is on stays on |

* **Order.** The parts are measured one after the other, always in the
  order of the table (OD, temperatures, FP as in legacy; FP and spectra by
  name), however the request is written.
* **Failures.** A part that fails is `()` in the result, the others are
  still measured, and `info.error` says what failed
  (`"od: HAL ..; fp1: .."`). A wrong request (an unknown key, a value out of
  range, a handler that does not exist) is an error at the call.
* **Exactly one result** arrives for each measurement, except that
  * a new `measure` for the **same handler** replaces the previous one,
    whose result is dropped (also if it is already waiting). Measurements
    for different handlers are independent, and may overlap;
  * a deactivation drops it;
  * a restart of the reactor process loses it. Guard against that as in
    section 9.5.
* During a pause the result waits; a measurement interrupted by a fault
  or a restart of the HAL ends with an error.
* The script's other handlers run while it measures.

Each reading is an atomic operation of the HAL
([hal.md](hal.md), "Atomic measurements"): a measurement with its own
illumination never sees another script's light, and no script needs to own
the laser or an LED to measure with it. An OD measurement of 4 readings
takes about 4 s.

OD is not computed by the runtime. The legacy formula lives in the scripts
(`od`, per reading): `r = log10(zero / raw)`, `OD = b·r + a·r²` with the
constants `a` = 0.226, `b` = 1.833 and the calibrated `zero`; a raw
reading of at most 0.001 gives OD 0.

### 5.3 Timed actions: `pump_run` and `pulse`

```rhai
pump_run("pump2", 5.7, #{ dir: 1, done: "pumped_out" });    // pump 2 for 5.7 s
pulse("led_d", 0.1, 12.0);                                   // LED D at 0.1 for 12 s
pulse("uv", 1.0, 30.0, #{ done: "dose_done" });
declare_event("pumped_out");                                 // (top level)
declare_event("dose_done");                                  // (top level)
on(event("chemostat.pumped_out"), "handle_pumped_out");      // (top level)
```

| Function | Notes |
|---|---|
| `pump_run(ns, seconds)`, `pump_run(ns, seconds, opts)` | 0 s stops the pump. `ns`: `"pump1"` … `"pump4"`. `opts`: `dir` (1 forward, the default; −1 reverse), `done` (event name), `args` (array: the event's arguments) |
| `pulse(ns, level, seconds)`, `pulse(ns, level, seconds, opts)` | `ns`: `"led_a"` … `"led_i"`, `"uv"`, `"laser"` (not `led_v`, `stir`, `heater`). `level` in (0, 1]. `opts`: `done`, `args` |

The HAL switches the resource on and, at the deadline, off again. The
duration therefore does not depend on the script, the runtime or any
communication delay, and the resource goes off even if the script or the
whole reactor process dies in the meantime. This is what replaces
"switch on, sleep, switch off".

* The script must own `ns`. `0 < seconds ≤ 86 400` (a `pump_run` also
  takes 0, which stops the pump); the HAL's own limits
  apply on top (a pump run at most 300 s, a pulse at most 3600 s).
* The resource's `hw.pumpN.dir` or `<ns>.level` must be 0, in the store and
  in this run's writes: otherwise it would
  fight the action. It stays 0 while the action runs.
* The action starts **when the run returns** (section 3.4), in call order.
  A failed run starts nothing. The run's actions must start within 10 s
  of the run's end (`ACTION_START_DEADLINE`, for all of them together):
  the HAL does not start one whose deadline passed before its turn came
  (a bus held by a long measurement) and answers `Timeout`; it is never
  made later. A `Timeout` therefore always means the action did not run;
  an action the HAL started in time counts as started, even if its answer
  comes after the deadline. The script waits for the HAL's answer; if the
  connection to the HAL is lost meanwhile, the start fails as
  `Unavailable` and may have been made. A HAL that does not answer at all
  is found hung by the reactor's HAL poll (about 10–15 s); the
  connection to it is then dropped, and the start fails the same way
  (`Unavailable`, it may have been made). The script is not wedged. If an action fails to start (the HAL rejects it,
  its deadline passed, or `Unavailable`), the later actions of the same run are not started either:
  each is an error in the script's log, and its `done` event occurs at once.
  **After `Unavailable` the action may still run:** the HAL may have
  started it before the connection was lost, or start it when it answers
  again, as long as its deadline has not passed. The script is not told:
  its `done` event has already occurred, and the end of such a run brings
  no further `done`.
  So a script that starts the waste pump before the medium pump pumps no
  medium when the waste pump could not be started.
* A new action on the same resource replaces the running one.
* `done: "x"`: when the action ends, **for whatever reason**, the event
  `<script>.x` occurs, with `info.time` = the time the HAL stopped it.
  `x` must be declared with `declare_event` (section 3.1).
* An action that ends early (the HAL stopped it, the lease was lost, the
  device faulted or was removed, the HAL restarted) is a warning in the
  script's log, e.g. `pump2 ended early (fault) after 2.1 s of 5.7 s`. One
  that the HAL rejects is an error there, and its `done` event occurs at
  once. Either way the chain continues. Being replaced by the script's own
  next action is not a warning.
* No `done` event comes when the script was deactivated in the meantime
  (the HAL stops the action because the lease is released), nor after a
  restart of the reactor process. Hence the rule of section 3.5.
* Actions are never repeated automatically: a dose is given once.

### 5.4 Recording and logging

| Function | Notes |
|---|---|
| `log(msg)` | a line in the reactor process's log (the journal: `journalctl -u chibiosq SCRIPT=<name>`) |
| `log_warn(msg)`, `log_error(msg)` | the same, at level warning or error. Only in the log, not in the experiment's records. Written at once, also by a run that fails afterwards |
| `print(x)`, `debug(x)` | like `log` |

Pass a string to `log`: `log(x)` with a *number* is Rhai's logarithm.
`log*` are also allowed at the top level (without the event record).

**Recording.** A variable's history comes from its declaration: every
variable with `record: true` (the temperatures, the recorded raw outputs,
recorded controller variables) has one. There is no recording call, and a script cannot
change this while it runs.

The user can record a variable a script did not declare, and stop recording
one it declared `record: false`, while the experiment runs
([design.md](design.md) 7.14, `chibioctl record`, the web UI's Variables
tab). A script is not told and does not notice: whether a variable has a
history is no part of its behaviour. What the user cannot do is take away a
`record: true` the script declares — a script that records a variable keeps
it recorded.

* A script's thread marks a consistent state after each handler run (a
  checkpoint, [design.md](design.md) 6.10), stamped with the time the run
  ended. The device variables (`hw.*`) are sent by the reactor's adapters
  thread, which checkpoints at most once a second.
* At each checkpoint the recorded variables of that sender that changed
  since its previous one get one history row, with that checkpoint's
  time: one value per variable and checkpoint. A variable that changed
  twice between two checkpoints keeps only its last value; one that
  didn't change gets no row, and readers carry its last value forward. A
  variable without a value (a sensor never measured) gives a gap, not a
  value.
* So record what has a meaning at any time (a set-point, a status, a
  controller output) and the results of a step, each as its own
  controller variable written in the step's run. Results written in one
  run land in the same row; the `hw.*` values the run wrote land in a row
  of the adapters thread, up to a second later.

The history plots of the web UI and the CSV export read these rows
([design.md](design.md), "Experiments and data").

---

## 6. Private memory: persist and state

A script has three kinds of data. Choosing the right one for each value is
most of the design of a script.

| | Controller variables | `persist.x` | `state.x` |
|---|---|---|---|
| Visible to | everyone: UI, `chibioctl`, other scripts | the script only (readable through the API for debugging) | the script only (likewise) |
| Declared by | `declare_variable(..)` with metadata | `persist.x = default;` at the top level | `state.x = default;` at the top level |
| Types | float, int, bool, string | those, plus arrays and maps of plain data | the same |
| Written by | the script or the user, by `direction` | the script | the script |
| Recorded | if `record: true` | no | no |
| At a deactivation (user, self, end of the experiment) | kept; outputs with `persist: false` go back to their default | **kept** | **reset to the defaults** |
| After a restart of the reactor process | restored from the stored state; outputs with `persist: false` only if the script was active, otherwise at their default | restored | restored if the script was active, otherwise at the defaults |
| In a new experiment | defaults | defaults | defaults |
| Typical use | set-points, user parameters, results, status | controller integrals, histories, counters, anything that must survive switching the controller off and on | bookkeeping of the current activation: the step of a sequence, the start time of a sequence, "warning already given" |

In short: what others should see is an output; what the user sets is an
input; what the controller must remember for the whole experiment is
`persist`; what describes "where am I right now" is `state`. A value that
the script computes and that should also be shown or plotted is kept in
`persist` or `state` *and* copied to a controller variable when it changes.

`state` is not lost at a restart of the reactor process: the scripts that
were active continue where their last checkpoint left them. It is lost at
every deactivation, by design, so that an activation always starts a
sequence from its beginning.

### 6.1 Rules for `persist` and `state`

* **Declaration.** Assigning `persist.x = <default>` or `state.x =
  <default>` at the top level declares the field. After loading only
  declared fields exist; reading or writing another one is an error that
  lists the declared names (`persist.integal is not declared (declared:
  integral, last_target)`).
* **Types.** A field keeps the type of its default: int, float, bool,
  string, array or map. Ints and floats convert into each other, except
  that an int field takes only integral floats (declare `0.0` for a
  float). Arrays and maps may contain numbers, bools, strings, `()` and
  further arrays and maps; their contents are not type-checked. Function
  pointers and other objects are rejected, as are NaN and infinities.
* **In-place mutation works:** `state.count += 1`,
  `persist.history.push(x)`, `state.m.x = 3`.
* **Transactions.** A handler works on a copy. When the run returns
  normally the copy becomes the committed memory; when it fails or is
  stopped the copy is discarded. The handler then runs again from the top
  at its next event, with the memory as it was.
* **Size.** The committed memory of a script (both maps together) may
  not exceed 256 KiB serialised; a run that would exceed it fails. Each
  field travels to the database as one message of at most 4 KiB with its
  key: a field larger than that (about 3.5 KiB serialised) is not
  recorded and so not resumed (a warning in the log). Split larger data
  over several fields, and keep histories bounded
  (`if h.len() > 10 { h.remove(0); }`).

### 6.2 Checkpoints

The runtime keeps a reactor's state as entries, a key with one value
each ([design.md](design.md) 6.10):

* the set of active scripts;
* each field of each script's committed `persist` and `state`;
* the timers of the active scripts, and when each handler last ran
  (for `info.dt` and `info.first`);
* the values of all variables with `persist: true`: controller variables, the
  raw outputs and their configuration.

Pending one-shots and queued events are not part of it: they live
only in memory and are lost at a restart of the reactor process
(section 3.3).

A script has at most 256 such keys (its fields, timers and last runs);
one more is an error, at load for a
declared field, else of the run that would create it.

After a handler run the script's thread sends the script's changed
entries and a **checkpoint**: everything it sent before is a consistent
state of the script (the device's other keys are sent by their own
owners, each with its own checkpoints). A checkpoint always holds
committed memory, never the working copy of a run in progress. The
datalogger writes the latest checkpoint of each sender into the
experiment's database with its next periodic commit (every 60 s), at once
when a sender's connection ends (its process ended), and when the manager
asks for it (after it starts or stops the reactor's run).

After a crash of the reactor process a script therefore continues from
its last checkpoint, normally that of its last run; after a crash of the
datalogger it can be up to a minute old, and after a power loss of the
controller older ([design.md](design.md), "Experiments and data", for
when commits become durable). A script must tolerate being set back: it
re-reads the present from the hardware and the store instead of trusting a
remembered output, and the "chains start at a timer" rule (section 3.5)
covers lost steps and lost pending one-shots and events.

When a script is loaded with saved memory, the top level runs first
(declaring the fields with their defaults), then the saved values
overwrite them. A saved field that is no longer declared, or whose type no
longer fits, is dropped with a `state_field_dropped` event; a newly
declared field keeps its default. This only matters during development:
the software is not upgraded during an experiment.

---

## 7. Limits and failures

| Limit | Value |
|---|---|
| Script, variable, field and event names | `[a-z][a-z0-9_]{0,31}` |
| `every(p)` | `p` ≥ 1.0 s |
| `emit_after(d, ..)` | 0 ≤ `d` ≤ 86 400 s |
| `hold` | (0, 86 400] s |
| `pump_run` / `pulse` duration | (0, 86 400] s, and 0 for `pump_run` (stops the pump); HAL: pump run ≤ 300 s, pulse ≤ 3600 s |
| OD readings of one measurement | 1 to 16 |
| Rhai operations of one handler run | 1 000 000 |
| Call depth | 32 |
| String length | 65 536 characters |
| Array / map size | 10 000 elements |
| One `persist` or `state` field, a variable's value | recorded and resumed only if it fits one 4 KiB message with its key (else a warning, not recorded) |
| `persist` + `state`, serialised | 256 KiB |
| Arguments of an event or one-shot | 4 |
| Memory of the reactor process (all its scripts) | 32 MiB by default (the supervisor's `--reactor-memory-max`); over it the process is killed and restarted |
| Duration of a handler run | 10 s |
| Script thread without progress | 30 s |
| Script thread at real-time priority without a pause | 50 ms of CPU time, then paused for 1 s |

**A failed run.** Any error in a handler (a Rhai error, a `throw`, a
rejected write) and a run over its limit of time or operations end that run
and discard its effects. The runtime logs the failure (a warning in the
reactor process's log with the script, handler, error message, line and column;
`journalctl -u chibiosq TARGET=script_failure`), sets the script's "last
run failed" status (`last_error` in `status/script/<script>`, which the
UI shows). It writes no
record: a failed run changes no state. The event that triggered the run is
consumed.

**A failure is only a diagnostic.** There is no permanent failed state. The
script's status carries a "last run failed" indication with the message
(`last_error`); the next successful run clears it. The script stays active
through failures: its handlers keep being invoked at their next timers and
events, even if every run fails, and its ownership, outputs, `state`,
`persist` and timers are neither released nor reset because of a failure
(outputs keep the values of the last run that succeeded). Failures do not
count and do not survive a restart. Other scripts are not affected, and
a script that depends on one whose last run failed (`needs`) is not
affected either: a script is a dependency as long as it is active. A script
that wants a permanent failed state implements it itself (a
controller variable it checks, and `deactivate()`); the runtime may later give scripts
more power over their own activation.

**A wedged script.** A script thread that makes no progress for 30 s (in a
run that hangs in a native call, or late for a timer) is *wedged*. Starting
a run's timed actions (`pump_run`, `pulse`, after the run) counts like
the run: a start has a deadline of 10 s, after which it fails (see 5.3), and a
hung HAL's connection is dropped after about 15 s, which fails it too,
so only a stuck reactor makes that wait longer. Its
outputs are no longer renewed by the adapters (as if its owner were
unhealthy: the HAL's lease and TTL make them safe). A wedged script cannot
be recovered in this process (a thread cannot be killed), so the reactor
process restarts itself:

1. the failure is reported (log, the script's status, and the key
   `status/stalled/<script>`, which the script monitor sends because the
   wedged thread cannot; the message says the script is wedged);
2. the leases are released (outputs go safe; the HAL's TTL and lease cover
   whatever this misses; bounded, the process leaves after 5 s anyway) and
   the process exits with code 70. Nothing extra is saved: every script's
   last checkpoint is already with the datalogger, and the wedged run's
   own effects are discarded as for any failed run;
3. the supervisor respawns it with its usual back-off, and the reactor
   resumes from the stored state like after any restart (section 8, item 7):
   the scripts that were active are activated again without the activation
   check, their outputs are re-applied, and what became due runs once.

Nothing else follows from a wedge: no script is left failed, inactive or
released because of it. A panic in the runtime itself (outside the native
functions, whose panics are script errors) ends the run, not the thread: it
is a failed run.

**A script that hogs the processor.** Script threads run at real-time
priority (on the device; `CHIBIO_RT=off` turns it off). A script thread
that computes for 50 ms of CPU time without blocking (a long loop, without
a wait for the HAL or the end of its run) is paused for 1 s at its next
Rhai operation, and then may run 50 ms again, so a script stuck in a loop
gets about 5 % of the processor and cannot starve the rest of the reactor.
The pause is not an error: the run goes on afterwards, and the pause counts
towards the run's 10 s. Each pause is logged, and the script's status
counts them (`rt_throttles` in the key `status/script/<script>`).

**What cannot be caught.** A stop (deactivation) and the limits of time and
operations terminate the run; `try`/`catch` does not catch them (the run
then counts as failed, except after a deactivation).

**Deactivation while a handler runs.** Every further runtime call fails, and
the run has no effects, even if it reaches its end.

**Safety does not depend on scripts.** The limits that protect the
hardware and the culture are enforced below the scripts: the set-point cap
(section 2.1), the ranges of the raw variables, the lease and time-to-live
renewal tied to the script's health (section 4.3), and in the HAL the
thermal interlock, the actuator envelope and the watchdog
([hal.md](hal.md); [design.md](design.md), "Safety"). A script that is
wrong can ruin an experiment; it cannot overheat a reactor.

Notes on Rhai as configured here:

* Rhai's keywords and the words it reserves for future use (`default`,
  `go`, `match`, `case`, `new`, `var`, `thread`, `null`, …) cannot be used
  as plain names: not as variables, not as function names, not as unquoted
  map keys (quoted, `#{ "if": 1 }` is fine). The script API avoids them
  throughout — that is why the metadata key is `defaultvalue` and not
  `default`. `export` and `import` are Rhai's own keywords too; modules are
  disabled here, so neither does anything. Such a word is also a poor
  **name for a controller variable**: `declare_variable("go", …)` loads,
  but no script can then read it, since reading one is `<script>.<name>`.
* Scripts cannot access files, the network or a clock other than through
  the functions of section 5. A panic in a native function is caught and
  becomes a script error.
* Rhai limits the nesting depth of expressions and statements; keep
  handlers shallow.

---

## 8. Lifecycle as seen from a script

```mermaid
stateDiagram-v2
    [*] --> inactive: reactor joins the experiment, or the script is added
    inactive --> idle: activate
    idle --> in_handler: timer, event or result due
    in_handler --> idle: run returns
    idle --> inactive: deactivate
    in_handler --> inactive: deactivate
    in_handler --> idle: run fails (error, limit): diagnostic "last run failed"
    inactive --> [*]: experiment ends
```

The states are those the status API reports (`loaded` before the join,
then `inactive`, `idle`, `in_handler`; in the key `status/script/<script>`,
which the UI shows, a run appears as `in_handler` only once it has taken
100 ms). Whether the last run failed is not a
state but an indication next to it (`last_error`, set by a failed run,
cleared by the next successful one or by an activation).

1. **Join.** Once per experiment and reactor: the configuration is
   validated, the scripts are loaded from the experiment's copy of the
   library (section 2.2), each top level runs, the controller variables are declared in the store. Every script
   is inactive, also once the run starts; the user switches scripts on
   (item 3). Experiment time runs from here. A script **added** to
   the running reactor later (design.md 7.4) goes through the same: its
   file is checked, the set validated with it, its top level run, its
   controller variables declared; it is inactive, and the others are not touched.
2. **Settings.** Inputs and bidirectional variables can be written at any
   time from the join on, also while the script is inactive. A script
   reads its inputs when it uses them, so a change takes effect at the
   next handler run.
3. **Activation** (switch-on).
   * `lifecycle("check")` runs first, if declared (section 3.8): read-only;
     if it throws, the activation is refused with the thrown message and
     nothing changes.
   * Then ownership is taken (an error names the script that holds a
     resource; a manual session yields). The owned outputs start at their
     defaults.
   * Then `lifecycle("enabled")` runs; an error in it refuses the
     activation (its effects are discarded, the resources released). A
     `script_activated` event is written.
   * Then `lifecycle("started")` runs, and the timers start: every `every`
     handler is due at once.
   * Activation is possible only while the reactor is joined and not
     paused. Activating an active script does nothing.
4. **Running.** Handlers run as their timers and events become due.
5. **Pause.** While the device is faulted or absent, or the HAL is down,
   no handler starts. Memory, timers and queued events are kept; on
   recovery due handlers run once (section 3.3). The outputs are
   re-applied by the runtime.
6. **Deactivation**, by the user (one script, or all scripts of the
   reactor at once), by the script itself (`deactivate()`), or at
   the end of the experiment: a running handler is stopped without
   effects (after `deactivate()` the run's effects are applied first),
   one-shots, queued events and the completions of running timed actions
   are dropped, the resources are released and go to their defaults,
   `state` and the `persist: false` controller variables are reset. `persist` and the
   other controller variables are kept. A `script_deactivated` event records who did it
   (`user`, `self`, `experiment_end`). Deactivation is accepted
   in every state of a joined reactor, also while paused.
7. **Restart of the reactor process** (crash, update between experiments,
   reboot): the scripts are loaded again, memory and variables are
   restored from the stored state (each script's last checkpoint), and the scripts that were active are
   activated again **without** `lifecycle("check")` and
   `lifecycle("enabled")`: only `lifecycle("started")` runs, first. Their
   outputs are re-applied, their timers continue (pending one-shots and
   queued events are lost), and a timer that became due during the
   downtime runs once, with `info.dt` covering the downtime (after a
   reboot, the controller's downtime is not counted: experiment time
   continues from the newest stored time). A script whose resources
   are meanwhile held by another script stays inactive.

---

## 9. How to write a script

The standard scripts are the models: read
[`scripts/std/thermostat.rhai`](../scripts/std/thermostat.rhai) for a
single periodic controller and
[`scripts/std/chemostat.rhai`](../scripts/std/chemostat.rhai) for a sequence with
waits. The rules below are the ones they follow.

### 9.1 Layout of a script file

1. A header comment: what the script does and which legacy function it
   ports (with the `app.py` line range), what it owns and needs, its
   controller variables, events and private memory, the legacy quirks it
   keeps, and its **intended deviations from legacy**, each with its
   reason.
2. `describe`, `needs`, `own`.
3. The controller variables, each with `label` and `group`, a `unit` where
   there is one, `min` / `max` for every number the user can set, and
   `choices` for every string input.
4. Constants, then the `on(..)` registrations.
5. The `persist` and `state` declarations, each with a comment saying what
   the field means and what its default stands for.
6. Helper functions, then the handlers in the order in which they run.

### 9.2 Inline the logic

Write the logic of a handler in the handler, top to bottom, in the order
in which it happens. A reader should be able to follow one control step
without jumping between functions and without reconstructing what a
record of twenty fields contains at each point.

* Use a helper function only where one is needed: for code that is called
  from several places (`refill()` in the chemostat), or to keep a loop body shallow.
* Give helpers **plain parameters** (`fn od_of(readings, zero)`), not a map that bundles the inputs, and
  let them read inputs and memory directly where that is clearer than
  passing them.
* Do not split a controller into "collect inputs into a map", "pure step",
  "write outputs from a map". The indirection hides which legacy line a
  statement corresponds to.

### 9.3 Comment each block, and cite legacy

Every block of a handler gets a comment that says what it does. For
control logic the comment also names the legacy code it mirrors (function
and `app.py` line range on `legacy`) and says what was adapted. Code that
has no legacy counterpart says so ("new in the rewrite"). This makes a
port reviewable line by line, which is how deviations are found.

`thermostat.rhai` is the model:

```rhai
    // PI step with the +-2 deg C band: I gain 0.0005 per s, P gain 0.25
    // inside the band and 0.5 outside. Legacy, app.py:869-876.
    let e = target - ir;
    let integral = persist.integral;
    let p = 0.0;
    if e.abs() < 2.0 {
        integral += 0.0005 * PERIOD * e;
        p = 0.25 * e;
    } else {
        p = 0.5 * e;
    }

    // Integral reset on a set-point jump > 2 deg C, else clamp to [0, 1].
    // Legacy, app.py:878-883 (last_target starts at -1: reset on the first run).
    if (target - persist.last_target).abs() > 2.0 {
        integral = 0.0;
    } else if integral < 0.0 {
        integral = 0.0;
    } else if integral > 1.0 {
        integral = 1.0;
    }
    persist.integral = integral;
    persist.last_target = target;

    // Duty = P + I clamped to [0, 1]. Legacy, app.py:887-903 (the
    // heater's on/off flag follows from duty > 0 in the HAL).
    hw.heater.duty = clamp(p + integral, 0.0, 1.0);
```

### 9.4 Scripts cannot sleep: continuation-passing style

Legacy code is full of `time.sleep`: switch the stirrer off, sleep 5 s,
measure, set the pumps, sleep for the pump's on-time, switch the stirrer
on. A script cannot do that: there is no `sleep`, a measurement returns
nothing at the call, and a handler's writes take effect only when it
returns.

A sequence with waits is therefore written in **continuation-passing
style**: each step is a handler that does its work and then names what
continues the sequence, either

* a one-shot, `on(after(delay), "handle_next")`, for a plain wait;
* a measurement, `measure(request, "handle_next")`; or
* an event: the completion of a timed action it starts (`done: "x"`), or a
  named event of another script.

Then it returns. Between steps the script is idle; it holds no thread
hostage and other events can be handled.

The chemostat is the worked example. Legacy `runExperiment`
(app.py:2152-2293) is, in outline:

```
stirrer off; sleep 5 s; measure; set the pump rates; start the pumps;
sleep pump 2's on-time + 0.5 s; stirrer on; sleep until 60 s are over
```

`chemostat.rhai` turns this into a few short handlers:

```rhai
declare_condition("settled");                            // still: measure now
declare_event("pumped_out");                             // pump 2's completion
on(every(60.0), "handle_tick", #{ clear_events: true }); // the chain starts at a timer
on(released("settled"), "handle_measured");              // nobody measures any more
on(event("chemostat.pumped_out"), "handle_pumped_out");  // pump 2's completion

// The write applies when the handler returns, so the settling cannot be
// waited for here: it continues in 5 s.
fn handle_tick(info) {
    if is_held("settled") { return; }                    // still measuring: skip this minute
    hw.stir.level = 0.0;
    on(after(5.0), "handle_settled");
}
fn handle_settled(info) { emit("settled"); }

fn handle_measured(info) {                               // (simplified)
    pump_run("pump2", run_time(chemostat.pump2_rate), #{ done: "pumped_out" });
    pump_run("pump1", run_time(chemostat.pump1_rate));
}
fn handle_pumped_out(info) { hw.stir.level = chemostat.stir_level; }
```

```mermaid
sequenceDiagram
    participant C as chemostat
    participant H as HAL
    participant O as od
    participant T as turbidostat
    Note over C: handle_tick, every 60 s
    C->>H: stirrer off
    Note over C: one-shot after 5 s, liquid settles
    C-->>O: chemostat.settled (od holds it)
    C-->>T: chemostat.settled (turbidostat holds it, sets the rates to 0)
    O->>H: OD measurement
    H-->>O: handle_readings, the result; od releases
    O-->>T: od.value is updated
    Note over T: regulation, sets the pump rates; turbidostat releases
    Note over C: handle_measured: nobody holds the condition
    C->>H: pump_run pump2 and pump1, timed by the HAL
    H-->>C: chemostat.pumped_out (pump 2 is done)
    C->>H: stirrer on
```

What the example shows:

* **Each handler is one step**, and its last statements say what comes
  next. Reading the handlers in order reads the sequence.
* **A measurement is a step boundary**, like a wait: the handler that
  starts it ends, another one gets the result.
* **The data for the next step travels in `state`**, in variables, or as
  arguments of the one-shot or event (section 3.1). Local variables do not
  survive a handler. What must outlive the activation is in `persist`.
* **A timed action replaces a sleep.** Legacy slept for pump 2's on-time;
  here the HAL times the pump and reports its end. The dose is exact even
  if the script is busy or dies.
* **A condition replaces knowing each other.** The chemostat does not know
  who measures, or how long that takes.
* **The chain starts at a timer.** `handle_tick` is the only entry point,
  and drops what is left of the previous chain (section 3.7).

### 9.5 Guard against stale and lost continuations

Between two steps anything can happen: the reactor is paused for a minute,
the process restarts, a step fails. The runtime removes the simplest case
itself: at a **deactivation** all pending one-shots, queued events and
measurements are dropped and `state` is reset, so a re-activated script starts clean and no
old continuation arrives. The remaining cases are the script's:

| Case | Guard |
|---|---|
| A continuation arrives late (after a pause or a restart) and the script has moved on | `clear_events` on the timer that starts the sequence (section 3.7). Otherwise number the sequence in `state`, pass the number along as an argument, and compare |
| A continuation never arrives (a step failed; a one-shot, event, completion or result was lost in a restart) | let the periodic tick start over, and bound every `hold` |
| A step fails half-way | check `info.error` of a measurement, catch what else can fail, put the outputs into a sane state and return normally, so that these writes apply |
| The first tick after a pause carries an old due time | decide on `now()`, not `info.time` |
| The time since the last step is unknown or huge (`info.missed`, a long `info.dt`) | skip what depends on it |
| Re-entry: the tick comes while a sequence runs | `clear_events`, if the tick is to start over; a flag or phase in `state` otherwise |

### 9.6 Timed actions instead of sleeps

Whenever the *length* of something physical matters (a pump dose, a light
pulse, a UV dose), use `pump_run` or `pulse`, not "on, one-shot, off":

* the HAL's timing is precise and independent of the script;
* the output goes off even if the script fails in between;
* with `done` the script learns when it ended, early or not.

A one-shot is right for waits that are not an output being on, such as
settling.

To run a pump for a share of the time, start a `pump_run` in every period:
`chemostat` does so each minute. Remember that a timed action needs
`hw.pumpN.dir` to be 0.

### 9.7 Keep legacy quirks

Control loops and device handling stay close to the legacy code, including
logic that looks odd: thresholds, magic constants, the order of steps, an
off-by-one in a history window. Such quirks very often fix a real problem
of the hardware or the biology that is not written down anywhere.

* "Close" means: given similar behaviour of the culture, the script and
  legacy produce the same control output, within measurement noise and
  timing imprecision. The structure of the code may differ; it has to
  (section 9.4).
* Keep the quirk and say so in a comment (`turbidostat.rhai`: the `0.07` that pump 2 runs longer).
* Do not add checks, filters or special cases of your own without a
  reason of that kind. Extra robustness that changes the control output
  is a deviation.
* A deviation that is necessary (a legacy crash, a consequence of the
  event model, a decision of the user) is listed in the script's header
  with its reason.
* An idea for *improving* legacy logic goes to [todos.md](todos.md), not
  into the script. A difference found later goes to
  [todos.md](todos.md) until it is decided.

### 9.8 Other practical rules

**Ownership and `needs`**

* Own exactly the resources the script drives. Reading needs no
  ownership, and measurements need none either.
* Declare `needs` for every script whose variables or events are used.
* Two scripts that own the same resource cannot be active together.
  Decide which scripts are alternatives (`legacy_control` and the
  others). Better: one script owns the resource and lets the others
  control it through bidirectional variables (`chemostat.pump1_rate`).
* A precondition for running belongs in `lifecycle("check")` with a
  message the user can act on, not in a handler that fails later.
* What must happen once when the script is switched on (e.g. a first
  set-point, an initial dose) belongs in `lifecycle("enabled")`; what must
  happen every time it starts running, also after a restart of the
  reactor (e.g. starting a chain of one-shots), in `lifecycle("started")`.

**Failing versus alerting**

* Let a run fail (throw, or do not catch) when the step cannot be
  completed and repeating it at the next event is right. The script stays
  active and the failure is shown to the user ("last run failed" in the
  script's status);
  a script that cannot work and should stop trying says so with
  `log_error` and `deactivate()`.
* Catch, clean up and return normally when the hardware must be left in a
  defined state, and report with
  `log_error`.
* Use `log_warn` for conditions the user should know about while the
  script keeps working, and log them **once**, not on every tick: keep a
  flag in `state` (`state.faults == 1` in the thermostat). The flag resets with the
  activation.
* A condition the user must see continuously is a controller variable (`od.status`), since the UI shows variables continuously and logs only under System → Log.
* Unknown input values cannot occur when `choices` is declared; do not
  re-validate what the store enforces.

**Units and names**

* Times are seconds, experiment time (`now()`); put `_s` in the
  name of a duration input (`interval_s`) and declare
  `unit: "s"`. Temperatures are °C. Levels and duties are 0 to 1. A pump
  rate is the fraction of its period, signed.
* Controller variables are named for what they are, in snake case, without
  the script's name (`turbidostat.target`, not `turbidostat.turbidostat_target`).
  Groups of related variables share a prefix (`pump1_rate`, `pump2_rate`).
* A controller variable that only reports status or progress gets `persist: false`,
  so that it does not show an old value while the script is off.
* Constants that legacy hard-codes stay constants (`const PERIOD = 30.0`),
  with the legacy name in a comment. Make an input only of what legacy
  let the user set, or of what a decision asked for.

**Recording**

* `record: true` for set-points, status values and a step's results
  that should have a history; write a step's results in one run, so
  they share a history row.
* Record what the analysis of an experiment needs, including the
  controller's outputs (the chemostat's pump rates are recorded).
* Temperatures are recorded by the runtime; scripts do not record them.

**Robustness**

* Read inputs when they are used, never cache them in memory: the user
  may change them at any time.
* Keep handlers short: they compute, and start what takes time.
* Bound every array in `persist` / `state`.
* Use 0.5 for the stirrer and keep to the legacy values and sequences for
  all actuators.

---

## 10. The standard scripts

The library is [`scripts/std/`](../scripts/std/). Six scripts are marked
`standard` and are preselected for a new reactor: `thermostat`,
`chemostat`, `od`, `turbidostat`, `zigzag` and `fluorescence`.
`legacy_control` is an alternative to all of them.

Each script's header is its detailed documentation.

### 10.1 How the scripts work together

```mermaid
flowchart LR
    TH[thermostat]
    CH[chemostat]
    OD[od]
    TU[turbidostat]
    ZI[zigzag]
    FL[fluorescence]
    TH -- "variable thermostat.thermalized" --> OD
    CH -- "condition chemostat.settled" --> OD
    CH -- "condition chemostat.settled" --> TU
    CH -- "condition chemostat.settled" --> FL
    OD -- "variable od.value" --> TU
    TU -- "condition turbidostat.od_updated" --> ZI
    ZI -- "variable target" --> TU
    TU -- "variables pump1_rate and pump2_rate" --> CH
```

| Script | Owns | Needs | Runs on |
|---|---|---|---|
| `thermostat` | `heater` | | `every(30)` |
| `chemostat` | `stir`, `pump1`, `pump2` | | `every(60)`; emits `chemostat.settled` |
| `od` | | `chemostat`, `thermostat` | `chemostat.settled` |
| `turbidostat` | | `chemostat`, `od` | `chemostat.settled`, updates of `od.value`; emits `turbidostat.od_updated` |
| `zigzag` | | `od`, `turbidostat` | `turbidostat.od_updated` |
| `fluorescence` | | `chemostat` | `chemostat.settled` |
| `stirring_monitor` (not standard) | | `chemostat`, `od` | `chemostat.stirring`, `chemostat.settled`, updates of `od.spread` |
| `pump3_manual`, `pump4_manual` (not standard) | `pump3`, `pump4` | `chemostat` | `chemostat.settled_before_wastepump`, `chemostat.settled_while_wastepump`, `chemostat.stirring_after_wastepump` |

A normal experiment: the user sets `thermostat.target`, fills the vial with
medium, activates `thermostat`, `chemostat` and `od`, and presses `od`'s
button Calibrate. `od` waits for the temperature and calibrates. Once `od.calibrated` is true, the user
inoculates and activates `turbidostat`. For a chemostat the user sets
`chemostat.pump1_rate` and `pump2_rate` instead.

How the scripts make sure that nothing is measured before the culture has
settled, that the pumps don't run while it is stirred, and so on, is in section 10.9.

### 10.2 `thermostat`

Keeps the culture at `thermostat.target` with the heater. Port of legacy
`Thermostat()` (app.py:839-915): a PI controller, every 30 s.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `target` | bidirectional, recorded, role `temperature_setpoint` | 37 °C | the set-point, 0 to 65 °C |
| `thermalized` | output, `persist: false` | false | the temperature has reached the target |

Each run reads the temperatures (`measure`), and when the reading arrives: P gain 0.25 within ±2 °C
of the target and 0.5 outside; I gain 0.0005 per second, accumulated only
within the band, reset on a set-point jump above 2 °C and clamped to
[0, 1]; duty = P + I clamped to [0, 1]. Private memory: `persist`
holds the integral and the last target; `state` the bookkeeping of the IR
readings and of `thermalized`.

`thermalized` is true once the smoothed IR temperature (first-order
filter, time constant 120 s) was within 0.5 °C of the target for 3
readings in a row. These are constants of the script. It then stays true,
even if the temperature wanders off, until the target changes, there was no
usable reading for 300 s, or the script is switched off. After a change of
the target that leaves the temperature within the tolerance it stays true.

| Deviation from legacy | Reason |
|---|---|
| The on/off switch (`Thermostat.ON`) is the activation; a deactivated script's heater goes to 0 | script system; replaces the legacy thread hand-over |
| No feed-forward for the cooling by incoming medium | it uses the external temperature, which is not reliable |
| Without a usable IR reading (no answer, a reading that fails or does not arrive within the period, or a glitch the HAL replaced by the previous value) the duty is the integral alone, lowered by 0.02 per run (0 within 50 runs, 25 min); no P. Logged at the first such run and when the duty reaches 0 | legacy regulated on the stale value and exited the whole program after 10 bus errors; here faults are handled by the HAL and the controller degrades in the safe direction |
| Targets up to 65 °C (legacy: 50 °C) | what we think the device can handle |
| `thermalized` and its filter | new; the OD calibration waits for it |
| The period is a constant; the duty is the only output | the HAL derives the heater's on/off from the duty |

The legacy gains are kept. They are slow by design: from a cold start to
35 °C the temperature is within 0.5 °C after 6 to 7 minutes on the device
and `thermalized` after about 12 to 13 minutes (the new rule applied to the recorded temperatures)
([measurements/thermostat-convergence-2026-12-10.md](measurements/thermostat-convergence-2026-12-10.md)).

### 10.3 `chemostat`

Moves the liquid. 5 s after the stirrer started (again), when it stirs
steadily, the script emits the condition `chemostat.stirring`; scripts that
measure the stirred culture hold it, and the stirrer does not stop while it is
held; a hold delays the stop by at most its length. Every `cycle` minutes the stirrer stops (once nobody holds `stirring`); 5 s later the script emits
the condition `chemostat.settled`. When no script holds it any more, the
culture is pumped: pump 1 (medium) runs for `pump1_rate` / `flow` seconds per minute of the cycle, pump 2 (waste)
for `pump2_rate` / `flow`, each at most all the time, and at most 300 s. The pumping has three phases,
each signalled in every cycle, also when no pump runs:

1. **Before the waste pump**: the script emits the condition
   `chemostat.settled_before_wastepump`. Pump 2 waits until nobody holds it any more and
   pump 1, if it runs in this phase, is done.
2. **With the waste pump**: as pump 2 starts, the event `chemostat.settled_while_wastepump`.
   When pump 2 is done, the stirrer starts.
3. **After the stirring restarted**: once the stirrer stirs steadily again (5 s
   after its start, in the run that emits `chemostat.stirring`), the event
   `chemostat.stirring_after_wastepump`. With a `stir_level` of 0, or if the stirrer
   stops before it gets going, it comes at once. Its argument is the time
   (`now()`) at which the stirring phase ends: the tick that begins the next
   cycle, `cycle` minutes after the one that began this cycle (already past if
   the stirrer stopped before it got going).

`medium_timing` says in which phase pump 1 runs (by default with pump 2, as in
legacy); `pump3_manual` and `pump4_manual` have the same choice for pumps 3 and 4
(section 10.7b). Pumps in the same phase run at the same time.

**Split doses.** With `"stirring_after_wastepump_splitdose"` a pump's dose of
`D` s for the cycle starts in phase 3 as well, but is split into `n` sub-doses
spread over the stirring phase. It is planned at phase 3 (`t3`), with the time
`W` = the end of the stirring phase − 5 s − `t3` (5 s of safety before the next
stop): `n` = min(⌊(`W` − `D`) / 3 s⌋ + 1, ⌊`D` / `dose_min`⌋), as many as fit
with at least 3 s from the end of one to the start of the next, none shorter
than `dose_min`. Each is `D` / `n` s, rounded to 1 ms, the last the rest, so
that they add up to `D`. The first starts at `t3`, the last ends 5 s before the
next stop, and the gaps between them are equal. With `n` ≤ 1 (a dose shorter
than 2 × `dose_min`, or a stirring phase too short) the dose runs in one piece
at `t3`, as with `"stirring_after_wastepump"`. A sub-dose that is due late (after a
pause) still runs if it ends before the next stop, in the 5 s of safety if need
be, and the next starts 3 s after its end at the earliest; one that would end
after the stop is skipped, with the rest of the dose, and a warning says how
much. The chemostat's ticks drop the pending one-shot of pump 1's next sub-dose
(`clear_events`) and arm it again. The split does not depend on the stirring:
with a `stir_level` of 0 it is spread over the time from the end of pump 2 to
5 s before the next stop. The gap (3 s) and the safety (5 s) are constants of
the scripts (`SPLIT_GAP`, `SPLIT_SAFETY`). With pump 1 in
phase 2, pump 2 is started first in the same run, so pump 1 does not start if
pump 2 cannot be started (section 5.3). While phase 1 is not over, the next cycle
waits, so the medium is always followed by the waste pump. What is left of the previous minute, after a pause, is
dropped (`clear_events`, section 3.7). While a script still holds the
condition when the next cycle should begin, that begins a minute later.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `stir_level` | input | 0.9 | the stirrer's level (legacy's default is 0.5) |
| `stir_idle` | input | 0 | the level the stirrer slows to while the culture settles, is measured and is pumped, instead of stopping; it stays too slow for a vortex (0.17 for the stir bars of the 2026-12 tests, whose lowest turning level is 0.14), so the bar never starts from rest. 0: it stops, as in legacy. Going back up from it has no HAL spin-up (that starts only from 0) |
| `pump1_rate` | bidirectional, recorded | 0 ml/min | how much pump 1 pumps |
| `pump2_rate` | bidirectional, recorded | 0 ml/min | how much pump 2 pumps; it removes less, since it draws air once the liquid is down to its tube |
| `cycle` | input | 1 min | how often to measure and pump, in whole minutes; legacy's is 1 |
| `stir_override` | bidirectional, advanced | −1 | 0 or more: while the stirrer is meant to run **and somebody holds `stirring`**, it runs at this level instead of `stir_level`, at once; without a holder it is ignored, and the release of `stirring` returns to `stir_level`, so a value left behind cannot outlast the hold. For another script that frees a stuck stir bar with pulse trains (the stirring monitor) while it holds `stirring`; it owns this variable (`own`), so the runtime sets it back to −1 when that script is deactivated |
| `flow` | input | 4 ml/s | the flow of a running pump, taken to be the same for both; 4 as legacy assumes it |
| `medium_timing` | input, choices | `"settled_while_wastepump"` | when pump 1 runs: `"settled_before_wastepump"` (phase 1: pump 2 starts once it is done), `"settled_while_wastepump"` (phase 2, at the same time as pump 2, as in legacy), `"stirring_after_wastepump"` (phase 3: once the culture is stirred again after pump 2), `"stirring_after_wastepump_splitdose"` (from phase 3, split over the stirring phase; see above). Read when the cycle's pumping begins |
| `dose_min` | input | 0.33 s | with `"stirring_after_wastepump_splitdose"`: the shortest sub-dose of pump 1. Read at phase 3 |

As in legacy, pump 2 does more than `pump2_rate` says until 10 cycles after
pump 1 last ran: every cycle it runs for at least 4 times as long as pump 1
plus 4.2 s, also without medium, and every fifth cycle for at least 15 s, to keep
its tubes clear. `pump2_rate` does not show these runs.

Pump 2 must remove more than pump 1 adds: if `pump2_rate` is
below that (4 × `pump1_rate` + 4.2 s × `flow` / `cycle`; legacy's formula) when it is time to pump, the script
raises it to that and logs a warning. The rates are not limited: with high
ones pump 2 still runs at the next cycle's measurement. Only the
turbidostat limits its own.

The rates keep their values until somebody changes them, also while the
script is off.

| Deviation from legacy | Reason |
|---|---|
| Pump 2 does not run at the start until there has been medium (legacy: always in the first 15 cycles) | not needed |
| After the last medium pump 2 runs in all of the next 10 cycles (legacy: may skip the first one) | simpler |
| The rates are in ml/min (legacy: the share of the time) | clearer |
| A pump runs for its share of 60 s per minute (legacy: of 63 s, `cycleTime` × 1.05) | the period is the minute |
| Pump 1 can also run before pump 2 or once the stirring restarted (`medium_timing`; legacy: always together, its "pump 1 after pump 2" is commented out, app.py:789-792) | the experimenter's choice, e.g. so that less fresh medium leaves through the waste tube; the default is legacy's |
| Pump 1's dose can be split over the stirring phase (`"stirring_after_wastepump_splitdose"`; legacy: always one run per cycle) | the experimenter's choice, so that the medium mixes in gradually; the default is legacy's |

### 10.4 `od`

Measures the OD whenever the culture has settled (4 readings, as legacy),
and sets `od.value` to the mean of their ODs. Other scripts subscribe to its
updates. When a measurement fails, or takes longer
than the 10 s that the chemostat waits, `od.status` says so until one succeeds,
`od.value` is not updated, and the first failure is logged.

It must be **calibrated first**, with a known OD in the vial: usually the
medium, before the inoculation. The user sets `true_od` and triggers
`od.calibrate` (a button). Once the thermostat reports `thermalized`, the
script collects raw readings, one per minute, until the last `window` of
them have settled:

* their `error` (the standard error of their mean) is at most `max_error`,
* their `drift` (the slope of a fitted line) is at most `max_drift` per
  minute, up or down, and
* they are not `drifting`: the drift does not differ significantly from 0
  (two-sided t test of the slope, p < 0.01).

Then the zero is computed from their mean, so that the vial reads as
`true_od`. Until then there is no OD, and the turbidostat does not pump.
While `thermalized` is false (e.g. after a change of the target) nothing is measured, but the readings are kept,
also over failed measurements, pauses and a restart of the reactor process. Switching `od` off cancels a calibration; the last zero, if there is
one, then stays. A calibration can be repeated at any time.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `true_od` | input, recorded | 0 | the OD of what is in the vial; used by the calibration only |
| `calibrate` | event | | starts the calibration |
| `max_error` | input | 0.01 OD | the largest allowed `error` |
| `max_drift` | input | 0.001 OD/min | the largest allowed `drift`, up or down |
| `window` | input | 20 | how many readings are taken for the calibration |
| `value` | output, recorded | 0 | the OD |
| `raw` | output, recorded | 0 | the mean raw reading of the last measurement, every cycle, also before the calibration (while calibrating only once the temperature is right); other scripts, e.g. the stirring monitor, use it |
| `calibrated`, `zero` | controller variables (`zero` recorded) | false, 0 | the result of the calibration |
| `status` | output | | what it is doing, in words |
| `spread` | output | 0 | the standard deviation of the last measurement's raw readings, with `raw` |
| `readings`, `error`, `drift`, `drifting` | controller variables | | the progress of the calibration |

`raw`, `zero` and `true_od` are recorded, so the raw readings and each
calibration are in the history.

| Deviation from legacy | Reason |
|---|---|
| The zero is measured, averaged until it has settled; legacy computed it from the last single measurement when the user entered an OD | calibrating too early was a problem in practice |
| No OD, and so no regulation, before the calibration (legacy used 65 000) | every experiment has its own calibration |

### 10.5 `turbidostat`

Keeps the OD at `target` by setting the chemostat's pump rates after each OD
measurement: legacy's PI controller (`RegulateOD`, app.py:1949-2062), with at
most `dose_limit` ml of medium per cycle (at most 5 ml; legacy: 4.8 ml, i.e. 1.2 s at 4 ml/s), and for
pump 2 4 times what pump 1 pumps plus 4.2 s, while pump 1 runs. The maximum protects against overflows when the
OD is wrong, e.g. because of a biofilm. It uses the chemostat's `flow`.
Each new OD is first emitted as the condition `od_updated` (with the OD as
its argument); the turbidostat regulates once that is released, so that a
script that sets the target for this reading (the zigzag) has done so. A
plain `updated("od.value")` in both scripts would not do: their handlers
run in parallel, in no defined order. A new OD that arrives while the last
one is still not regulated is skipped. The rates are set to 0 when the culture has settled, so that
without an OD no medium is pumped. The script owns the rates (section 4.3): when it
is switched off, they go back to what they were before.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `target` | bidirectional, recorded | 0.5 | the OD set-point |
| `volume` | input | 20 ml | the culture volume |
| `dose_limit` | input, 0 to 5 ml | 5 ml | the most medium pumped per cycle |

| Deviation from legacy | Reason |
|---|---|
| No pumping only after the first reading (legacy: the first two cycles); the flush cycles and the `pastpumping` rule are in `chemostat` | simpler |
| The proportional term uses the time since the previous reading (legacy: the time between the previous two cycle starts) | a missed reading is taken into account |
| The integrals start at 0 at every activation (legacy keeps them when OD regulation is switched off and on) | `state` |
| The maximum is `dose_limit` ml per cycle (at most 5) whatever the `flow` (legacy: fixed, 1.2 s) | clearer; the user can limit the dilution rate |
| A rise of the OD counts as a noisy jump (no medium) above 0.04 as in legacy, times the cycle in minutes, and above OD 0.5 times OD / 0.5 | growth is exponential: the fixed limit of legacy takes fast growth at a high OD for noise, and never dilutes |
| No zigzag | a script of its own (10.6) |

### 10.6 `zigzag`

Estimates the growth rate by moving the turbidostat's `target` up and down:
legacy's `Zigzag` (app.py:2064-2097). It runs on the turbidostat's condition
`od_updated`, so that the new target applies to the same reading, as in
legacy, where `RegulateOD` calls `Zigzag` first. The culture grows until two readings
in a row are above `target + width`. Then the turbidostat's target is
`target - 1.5 width`, until the OD is below `target - width`, and so on.
While the culture grows, from the sixth reading after a change on, each
reading moves `growth_rate` by 5 % towards the growth since the one before.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `target` | input | 0.5 | the OD around which to go up and down |
| `width` | input | 0.04 OD | how far |
| `growth_rate` | output, recorded | 2 per hour | the estimate |

The script owns the turbidostat's `target` (section 4.3): when it is switched off,
that goes back to what it was before.

| Deviation from legacy | Reason |
|---|---|
| The target is `target + width + 0.15` while the culture grows (legacy: 5), which makes no difference to the pumps | none (it makes no difference to the pumps) |
| The growth rate uses the actual time between two readings | legacy assumes a minute |

### 10.7 `fluorescence`

Measures one fluorescence channel whenever the culture has settled: LED B,
bands `CLEAR` (the base) and `nm510` (the emission), gain 10. The settings are
in the script; for other channels, copy and edit it.

| Variable | Kind | Meaning |
|---|---|---|
| `base` | output, recorded | the counts of the base band |
| `emission` | output, recorded | the counts of the emission band, divided by those of the base band |

### 10.7a `stirring_monitor`

Watches for a stuck stir bar (not in the standard set yet). A stuck bar does
not move at all, so while it should stir the culture is as still as after the
stop. The monitor compares single readings taken while the chemostat stirs
with the settled culture:

* **Settled** (it holds `chemostat.settled`): one dark reading and one of
  LED C (500 nm, at 0.1, band `CLEAR`, gain 9, minus the dark), and `od.raw`,
  `od.spread` from `od`'s measurement. They are the reference for the next
  stirring phase. LED C was chosen because it emits nothing below 460 nm.
* **Stirring** (it holds `chemostat.stirring`, so the stirrer does not stop
  meanwhile): single readings, one OD reading and one LED C reading in turn,
  0.5 s apart. After each, the evidence stuck : turning of all the phase's
  readings so far; once 4 readings (2 of each kind) are taken and they show
  the stirred culture clearly (−4 nats), it stops measuring for this cycle,
  else after 8 readings. A turning bar costs 4 readings (about 5 s), a stuck
  one 8 (about 12 s; in a one-minute cycle within the normal stirring).

It learns what stirred readings look like, because that depends on the
medium, the volume and the stirring level: at many levels the vortex does not
reach the optics, and a stuck bar cannot be told apart
([measurements/stuck-stirrer/](measurements/stuck-stirrer/README.md); the
design and the model in [stirring_monitor.md](stirring_monitor.md)). Per kind of
reading (OD, LED C), with d = ln(reading) − ln(settled reference):

* the readings of one phase share an error c of the phase and each has its
  own scatter e: stuck d = c + e, c ~ N(0, C⁰), e ~ N(0, W⁰); turning
  d = μ + c + e, c ~ N(0, C¹), e ~ N(0, W¹). The evidence of a phase is the
  exact log-likelihood ratio of all its readings (from their count, sum and
  sum of squares per kind), right for any number of readings and for stopping
  early;
* C⁰ is the change of the settled reference between cycles, W⁰ the scatter
  of one settled OD reading (`od.spread`), both learned from the settled
  readings;
* μ, W¹, C¹ are learned from the first 4 readings of each stirring phase
  (forgetting over 50 cycles), less the more the bar is believed stuck, and
  not from a cycle that looks more still than stirred; the first 20 cycles
  after an activation without a model, a change of the stirring level or a
  press of Relearn only learn: the bar must turn then. A warm-up cycle counts
  only if a reading lies more than 5 still SDs from the settled one: a bar
  stuck from the start is not learned as normal (the status then says that
  no vortex was seen);
* a cycle's evidence is clipped at 4.7 nats, so it takes 3 still cycles in a
  row to believe the bar stuck (one lifts the belief to about 10⁻³, two to
  0.11, three to 0.93); the belief starts at 10⁻⁵; per cycle the bar
  sticks with probability 10⁻⁵ and comes free with 0.01 (a two-state forward
  filter).

| Variable | Kind | Meaning |
|---|---|---|
| `stirring_stuck` | output, recorded | the belief that the bar is stuck, 0 to 1 |
| (pulses through `chemostat.stir_override`) | | while it holds `stirring`: a **wiggle** at the start of the stirring phase, then the readings 4 s later. A wiggle is trains of at most 1 s, 0.5 s apart with the stirrer off (the pauses count into its length; a train needs at least 0.3 s of it: 4 s is 3 trains), each at 1.0 with on = off, one pulse time per train drawn log-uniformly from 0.05–0.1 s, whole pulses only. It follows a cycle that looked still with a belief from 5·10⁻⁴ (a turning bar keeps it near 10⁻⁷), and a warm-up cycle without a visible vortex. Its length grows from 1 s at 5·10⁻⁴ to 4 s at 0.9, linear in the log-odds (about 1.25 and 2.7 s after 1 and 2 still cycles). Above 0.9 (believed stuck) every stirring phase starts with a 4 s wiggle until the bar turns again; on entering that state it logs the warning `the stir bar is stuck: wiggling it every cycle`. After 10 wiggles in a row at 4 s (warm-up included) it gives up until a phase shows the vortex, with a warning (none in the warm-up) and the status `the stir bar is stuck: gave up wiggling (please check it)`. |
| `armed` | output, recorded | the chance that a bar stuck from now on is believed stuck within 3 cycles, the least possible (each stuck cycle must give nearly the full 4.7 nats), 0 to 1; 0 while learning or where the vortex misses the optics |
| `detectable` | output, advanced, not recorded | what a stuck phase of 8 readings tells on average, in nats (shown up to 99); below about 0.3 the monitor is nearly blind |
| `status` | output | learning, watching, the bar is stuck, or that it cannot tell at this level |
| `wiggles`, `wiggle_s`, `wiggle_on` | output, advanced, recorded | the wiggles given since the activation, the last one's length (s, pauses included) and its trains' pulse times |
| `relearn` | event | forget the model and learn again (20 cycles); also drops a planned wiggle and the give-up count |

The dark reading is taken with whatever light is on; with an LED kept on by
another script the scatter is wrong.

### 10.7b `pump3_manual` and `pump4_manual`

Run pump 3 (or 4) for a fixed time in every chemostat cycle, in one of the
phases of its pumping (section 10.3), like pump 1 with `medium_timing`. Not in
the standard set; each needs `chemostat` and owns its pump. Before the waste
pump, it holds `chemostat.settled_before_wastepump` while its pump runs (for at most
`on_time` + 1 s), so pump 2 starts once it is done.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `on_time` | input, recorded | 0 s | how long the pump runs per cycle, forward; 0: it stays off. At most 300 s (the HAL's limit for one run); longer than the cycle keeps it running |
| `timing` | input, choices | `"settled_while_wastepump"` | the phase it runs in: `"settled_before_wastepump"` (`chemostat.settled_before_wastepump`), `"settled_while_wastepump"` (`chemostat.settled_while_wastepump`, as pump 2 starts), `"stirring_after_wastepump"` (`chemostat.stirring_after_wastepump`), `"stirring_after_wastepump_splitdose"` (from `chemostat.stirring_after_wastepump`, split over the stirring phase as pump 1's, section 10.3, up to the end that the event gives) |
| `dose_min` | input | 0.33 s | with `"stirring_after_wastepump_splitdose"`: the shortest sub-dose |

| Deviation from legacy | Reason |
|---|---|
| A time per cycle (legacy: Pump3/Pump4 `target`, the share of the cycle, −1 to 1) | simpler; forward only |
| The time can be split over the stirring phase (`"stirring_after_wastepump_splitdose"`; legacy: one run per cycle) | as for pump 1 |

### 10.8 `legacy_control`

The legacy software in one script, replicating `app.py` as exactly as the
runtime allows: the experiment cycle, thermostat, turbidostat, chemostat,
zigzag, light and OD calibration. It is an alternative to the
other scripts, and needs none of them; it cannot
be active at the same time as `thermostat` or `chemostat`, since it owns the heater, the
stirrer, pumps 1 and 2, the LEDs and the laser.

Activation is legacy's "Experiment start" (which also starts the
thermostat), deactivation "Experiment stop". The switches of the legacy UI
are inputs: `thermostat_on` (default on), `od_on`, `chemostat_on` (has an
effect only with `od_on`), `zigzag_on`, `light_on`, `fpN_on` (default
off). To calibrate, put a medium of known OD into the vial, wait for a
cycle, and write its OD to `calibrate_od`; until then `od_zero` is
legacy's 65 000. The switches, `stir_level` and `light_level` act at once
(`on(updated(..))`), as in legacy; the set-points act where legacy reads
them, at the next regulation step.

It keeps what the other scripts deliberately changed: for example
the thermostat's feed-forward term, the flush cycles, zigzag, pump 1's
restart in every cycle,
and regulating on a failed OD measurement (as a raw reading of 1). The
script's header lists the quirks and the deviations that remain; how it keeps
its steps in order is in section 10.9.

One cycle:

| Handler | When | What it does |
|---|---|---|
| `start_cycle` | every 60 s, or later if the last cycle took longer | light off, stirrer off |
| `handle_settled` | 5 s later | starts the measurement: 4 OD readings, temperatures, fluorescence |
| `handle_measured` | when it has ended | OD regulation, both pumps start, light on |
| `handle_pumped_out` | after pump 2's on-time + 0.5 s | stirrer on, ends the cycle |
| `handle_cycle_due` | at the end of the 60 s, but not before the stirrer has spun up | `start_cycle` |

Separately from that, the thermostat does a control step every 30 s
(`handle_thermostat`, `handle_temperatures`), and `handle_tick` restarts a
chain of steps that has broken off.

| Variable | Kind | Default | Meaning |
|---|---|---|---|
| `thermostat_on`, `thermostat_target` | input, bidirectional | on, 37 °C | the thermostat |
| `od_on`, `od_target`, `volume` | input (`od_target`: bidirectional) | off, 0.5, 20 ml | OD regulation; while it is off the pumps are off |
| `chemostat_on`, `chemostat_p1` | input | off, 0 | pump 1 at a fixed rate instead of by the OD; not limited to 0.02 |
| `pump1_direction`, `pump2_direction` | input | 1 | −1: reverse |
| `zigzag_on`, `zigzag_width` | input | off, 0.04 | zigzag around `od_target` |
| `stir_level` | input | 0.5 | the stirrer's level |
| `light_on`, `light_led`, `light_level` | input | off, `LEDD`, 0.1 | the light, on from the measurement to the end of the cycle |
| `calibrate_od`, `od_zero` | bidirectional | −1, 65 000 | the calibration |
| `fpN_on`, `fpN_led`, `fpN_level`, `fpN_base_band`, `fpN_emit1_band`, `fpN_emit2_band`, `fpN_gain` | input | off, .. | three fluorescence channels, N = 1 to 3 |
| `od`, `od_raw`, `growth_rate`, `pump1_rate`, `pump2_rate`, `cycles`, `fpN_base`, `fpN_emit1`, `fpN_emit2` | output, recorded | | the results |

### 10.9 What the scripts guarantee, and how

An experiment is only as good as the order of its steps: the OD of a swirling
culture is wrong, and medium must not be added without removing waste. This
section lists what the scripts make sure of, and by which mechanism. Keep it
intact when you change them.

#### The standard scripts

All of it rests on three things:

* **The chemostat alone moves the liquid.** It owns the stirrer and pumps 1
  and 2 (section 4.3), so while it is on neither another script nor the user
  can start them.
* **One chain of steps.** Off, settle, measure, pump, stir: each step starts
  the next one, and the chain starts at the tick, once per cycle (`chemostat.cycle`, normally a minute); if somebody holds `stirring` then, the stop comes at its release. The tick drops what is left of the
  last chain (`clear_events`, section 3.7), so that two chains never mix.
* **`chemostat.settled` is the permission to measure.** The scripts that
  measure do so only when they get this condition (section 3.6), and hold it meanwhile. The
  chemostat pumps and stirs only once it is released.

| Guarantee | How | Where |
|---|---|---|
| **Nothing is measured before the culture has settled** | The tick switches the stirrer off, and `settled` is emitted 5 s later. `od` and `fluorescence` start their measurements in the handler of `settled` and nowhere else | `chemostat`: `handle_tick`, `handle_settled`; `od`, `fluorescence`: `handle_settled` |
| **The culture is still until everybody has measured** | Everyone who measures holds `settled`. Only `stir()` switches the stirrer on, and it runs only after the release | `chemostat`: `on(released("settled"))` |
| **A script that hangs cannot stop the stirring** | A hold ends after 10 s at the latest | `hold("chemostat.settled", 10.0)` |
| **The stirrer stops in every cycle** | A holder of `stirring` (the stirring monitor, up to 38 s) only delays the stop until its release or the end of its hold; the tick remembers the stop (`state.stop`) | `chemostat`: `handle_tick`, `handle_stirred` |
| **An OD that was measured too slowly is not used** | When `od`'s hold runs out, the chemostat may already be stirring. `od` then ignores the result | `od`: `on(expired(..))`, `state.measuring` |
| **A minute is skipped rather than cut short** | If somebody still holds `settled` at the next tick (after a pause), the tick does nothing. The old chain continues at the release | `chemostat`: `is_held("settled")` |
| **The pumps don't run while the culture is stirred** (unless asked to) | Pump 2 starts only in phase 2, when the stirrer is off, and the stirrer is switched on when it is done (`pumped_out`; if a tick dropped that, the tick arms a one-shot for pump 2's end). Pump 1 in phases 1 and 2 is done by then: in phase 1 before pump 2 starts, in phase 2 because it runs for less than a quarter of the time (at most for as long, if both run all the time). Pumps 1, 3 and 4 run in the stirred culture only with `"stirring_after_wastepump"` or `"stirring_after_wastepump_splitdose"`. Split doses are planned to end 5 s before the next stop, and a sub-dose that would end after it is skipped | `chemostat`: `handle_measured`, `try_waste`, `handle_pumped_out`, `handle_tick`, `phase_3`, `split_step`; `pump3_manual`, `pump4_manual`: `split_step` |
| **Medium before the waste pump is always followed by it** | Pump 2 starts when `settled_before_wastepump` is released and pump 1 is done. The tick checks that too, in case the release or pump 1's `done` was dropped, and the next cycle waits while phase 1 is not over. Holders of `settled_before_wastepump` hold it for at most their run + 1 s | `chemostat`: `try_waste`, `handle_tick`; `pump3_manual`, `pump4_manual`: `handle_settled_before_wastepump` |
| **No pumping phase is lost** | Phase 3 comes once the stirrer stirs steadily; without stirring, or if the stirrer stops before that, at once | `chemostat`: `stir`, `handle_steady`, `stop` |
| **More waste is removed than medium is added** | `pump2_rate` is raised to 4 × `pump1_rate` + 4.2 s of pumping per cycle if it is lower | `chemostat`: `handle_measured` |
| **The turbidostat adds no medium without a new OD** | It sets both rates to 0 at every `settled`, and to something else only when `od.value` is updated. Without an OD they are still 0 when the chemostat pumps. The first OD after the turbidostat is switched on doesn't lead to pumping either, nor does one that is much higher than the last (noise; section 10.5) | `turbidostat`: `handle_settled`, `handle_regulate`, `regulate` |
| **The pumps use the rates for the new OD** | `od.value` is written in the same run in which `od` releases `settled`, so the turbidostat hears of it only afterwards. It therefore holds `settled` itself until it has set the rates, after the zigzag has set the target for the OD | `turbidostat`: `hold` in `handle_settled`, `release` in `handle_regulate` |
| **Only the turbidostat sets the pump rates while it is on** | It owns them (section 4.3). When it is switched off, they go back to what they were before | `turbidostat`: `own` |
| **A wrong OD cannot flood the vial** | The turbidostat pumps at most `dose_limit` ml of medium per cycle, which cannot be set above 5 ml | `turbidostat`: `dose_limit` |
| **There is no OD without a calibration** | `od` writes `od.value` only once it is calibrated, and not during a calibration (it measures every cycle all the same, for `raw`) | `od`: `handle_readings` |
| **The calibration starts only once the temperature has reached the target** | While it calibrates, `od` measures only if `thermostat.thermalized` | `od`: `handle_settled` |
| **A failed measurement changes nothing** | `od.value` is not updated, hence no pumping in this cycle. `od.status` says why | `od`: `failed` |
| **The heater does not stay on without a temperature** | Without a usable reading its duty falls to 0 within 25 minutes | `thermostat`: `control` |

When something goes wrong:

| What happens | What the scripts do |
|---|---|
| A handler fails | Its run has no effect (section 3.4) and the chain ends there. The culture stays still until the next tick |
| A measurement fails | `od` and `fluorescence` release `settled`; the turbidostat's own hold runs out after 10 s. The chain goes on without medium (with hand-set rates: with it) |
| The reactor is paused (a fault) | All outputs are off. Afterwards overdue steps run late, unless the tick is due too: then it drops them |
| A pump stops early | `pumped_out` occurs all the same, and the stirrer starts |
| The reactor process restarts | Holds, pending one-shots and events and the results of measurements are lost; `settled` counts as released, and the next tick starts over |
| The chemostat is switched off | The stirrer and the pumps go off; there is no `settled`, so nothing is measured |

Limits of this:

* **A `pump2_rate` that needs more than about 45 s per cycle breaks the sequence**
  (180 ml/min at a `flow` of 4 ml/s and a cycle of a minute). Pump 2 is then
  still running at the next tick. The tick drops its `pumped_out`, so that
  the culture is not stirred, and with a cycle of a minute the next measurement is made while it
  pumps. A `pump1_rate` above about 40 ml/min raises it that far, as does the
  turbidostat's 5 ml if `flow` is set below 0.5 ml/s.
* If pump 2 alone stops early or doesn't start, pump 1 still finishes its run, while the stirrer starts.
  Before the waste pump (`"settled_before_wastepump"`) the medium is already in when pump 2
  fails to start: the vial keeps it (the failure is an error in the log).
* With a phase 1 longer than the cycle (long runs before the waste pump) the
  cycles are longer; with `"stirring_after_wastepump"` a long run of pump 1 may still go
  on at the next cycle's measurement, as pump 2 may with high rates.
* Split doses are planned with the `cycle` that applies when the cycle's pumping
  begins. If `cycle` is lowered during the stirring phase, the stirrer stops
  before the planned end, and the remaining sub-doses may run while the culture
  settles and is measured.
* `fluorescence`, unlike `od`, uses a result that comes too late. The log then has a warning about
  the expired hold.
* After a crash of the datalogger the scripts continue from a checkpoint
  up to a minute old (section 6.2): they may measure less than 5 s
  after the stirrer stopped, or give a hand-set dose a second time.
* With hand-set rates the chemostat pumps in every cycle, whatever the OD.
* They cover only these scripts. A script of your own that measures must
  do it like `od`: in a handler of `chemostat.settled`, with `hold` and
  `release` (or, to measure the stirred culture, like the stirring monitor:
  under `chemostat.stirring`). Pumps 3 and 4 and measurements by hand (on the Manual tab) are possible at any time.

#### `legacy_control`

Here one script does everything, so no conditions are needed; like legacy
it relies on the order of its steps and on times.

| Guarantee | How |
|---|---|
| **Nothing is measured before the culture has settled** | The cycle's measurement is started only in its `handle_settled`, 5 s after `start_cycle` has switched the stirrer off. A new `stir_level` acts at once only while the stirrer is on (`state.stirring`) |
| **The pumps don't run while the culture is stirred** | The stirrer starts pump 2's on-time + 0.5 s after the pumps (`handle_pumped_out`), and pump 1 normally runs for less than a quarter of that. As in legacy, this is a wait, not the pump's report |
| **More waste is removed than medium is added** | Pump 2's rate is always 4 × pump 1's + 0.07, except in the flush cycles (0.25) |
| **Two chains never mix** | Each one-shot carries the number of its chain (`state.thread`, legacy's `threadCount`) and does nothing if there is a newer one. Likewise the thermostat (`thermostat_thread`) and the repeats of the pumps (`pump_thread`). `state.measuring` does that for the measurement |
| **A broken chain is restarted** | `handle_tick` (every 30 s) starts a new cycle if a step is more than 120 s late, and a thermostat step if one is 30 s late |
| **No medium on a sudden rise of the OD** | Above 0.04 pump 1's rate is 0 (not with `chemostat_on`). This also catches the first failed measurement, which counts as an OD of about 14 |
| **No medium in the first two cycles** | `regulate` (not with `chemostat_on`) |
| **The pumps are off without OD regulation** | Switching `od_on` on or off stops them; they are started only in `handle_measured`, while it is on, and repeated from there |
| **The heater does not stay on without a temperature** | Without a reading it goes off |

Its limits, which are legacy's:

* Pumps repeat their run every 63 s until the next regulation. If a cycle
  takes longer than that, they run again, possibly while the culture settles or is being measured. If
  a measurement is lost, they go on at the last rates until the chain
  is restarted.
* With `chemostat_p1` above 0.25, pump 1 runs longer than pump 2 in the
  flush cycles: medium is added while the culture is stirred, and not enough waste is removed.
* With a rate of pump 2 above 1 (`chemostat_p1` above 0.23) both the cycle and the time without
  stirring become longer than a minute.
* Several failed measurements in a row look like a steady, very high OD:
  pump 1 then runs at its maximum rate.

---

## 11. Testing a script

**Load check.** A script that is in the library directory is loaded for
the library listing, and a configuration is validated before a join
(section 2.2). Syntax errors, top-level rule violations and missing
`needs` show up there, with line and column, before anything runs.

**`chibioctl script test`** runs a script on a simulated reactor in
accelerated (virtual) time, in one process, without hardware and without
the rest of the stack:

```sh
chibioctl script test my_probe.rhai --sim 30m
chibioctl script test my_ctrl.rhai --sim 6h --lib std/thermostat.rhai \
    --init thermostat.target=30 --temp 22 --records 100
```

| Option | Meaning |
|---|---|
| `--sim <duration>` | simulated time (`90s`, `30m`, `6h`); hours run in seconds |
| `--name <name>` | the script's name; default: from the file name (`my-probe.rhai` → `my_probe`). It must be the name the script uses for its own variables |
| `--lib <path>` | attach a library script as well (repeatable), e.g. `std/thermostat.rhai` |
| `--with-std` | attach the standard scripts as well |
| `--script-dir <dir>` | the library (default `$CHIBIO_SCRIPT_DIR`, else `./scripts`) |
| `--init VAR=VALUE` | set an input or bidirectional variable before the scripts are activated (repeatable) |
| `--temp <°C>` | initial temperature of the simulated culture (default 25) |
| `--seed <n>` | seed of the simulator's noise |
| `--records <n>` | print only the last `n` records (default 40; 0 = all) |
| `--json` | print the result as one JSON document |

It runs the complete reactor runtime (variable store, adapters, script
host, the reactor's lifecycle, a datalogger in a temporary directory) on the simulator
backend of the HAL with its default safety limits and a trusted clock. It joins the scripts, applies `--init`,
activates **every** attached script in the order library scripts, then
the script under test, runs for the given time and prints the records, the
state of each script with its last error, the script's controller variables
and the alerts. The options come after the file name; `chibioctl script
test` passes them on to `chibio-script-test`, installed next to
`chibioctl` (its `--help` lists them; the global `chibioctl --json` is not
passed on). It also prints the scripts' log lines and failed runs. The exit code is 1 if any run failed, if a script's last
run was still failed at the end, or if the simulation stalled.

Every script is activated at the start, and the vial is blank. With the
standard scripts add `--init od.calibrate=true`; the calibration takes about
40 minutes from a cold start.

**The full stack on the simulator.** `chibio-supervisor` can run the whole
system against the simulator on any computer
([DEVELOPMENT.md](DEVELOPMENT.md), "Running the full stack"). Scripts are
then driven exactly as on the device: create an experiment, join with
library scripts (`--script NAME=PATH`; put your own script into the
library before you create the experiment), set inputs, run the
calibration, activate, and watch with `chibioctl reactor <dev> status`,
`records --follow`, `vars` and `chibioctl state <dev> --prefix
script/<script>/` (the committed `persist` and `state`) or in the web UI. `chibioctl sim inoculate` sets
the simulated culture's density.

**Rust tests.** The standard scripts are tested in
`crates/chibio-control/src/runtime/tests/std_scripts.rs`
([DEVELOPMENT.md](DEVELOPMENT.md), "Building and testing on the host"):

* *characterisation*: handlers of `thermostat`, `zigzag` and `legacy_control` are run
  and compared with vectors recorded from the legacy code
  (`tests/fixtures/vectors/`: `thermostat.json`, `regulate_od.json`,
  `regulate_od_random.json`, `zigzag.json`);
* *simulation*: scripts, store, adapters and the HAL core on the simulator
  backend and a virtual clock, e.g.
  the thermostat's blind mode with a failing IR thermometer, and the cycle
  of `legacy_control`.

The chemostat, the OD calibration and the turbidostat are tested in
`crates/chibio-control/src/reactor/tests/nextgen.rs`.

A new control script that ports legacy logic should get the same two
kinds of test: vectors from `app.py` for its control law, and a simulated
run for its sequence.

**On the device.** Only after the script behaves on the simulator, and
only within the rules for the lab hardware: targets of at most 37 °C, stirring at 0.5, pumps for a few seconds with
the tubing unconnected ([DEVELOPMENT.md](DEVELOPMENT.md), "Running tests
on the device"). Nothing in the software enforces these limits: they are
the tester's job.
