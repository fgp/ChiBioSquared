# ChiBioSquared user manual

This manual is for people who run Chi.Bio reactors: growing cultures as
turbidostats or chemostats, watching them, and getting the data out. It
describes what you see and do. How the software works inside is in
[design.md](design.md); how to write your own control scripts is in
[controlscripts.md](controlscripts.md).

Contents: 1. Overview and concepts, 2. The web interface, 3. chibioctl,
4. Control scripts in brief, 5. Data and export, 6. Clock and time,
7. Safety behaviour the user should know, 8. System setup notes,
9. Troubleshooting.

## 1. Overview and concepts

### 1.1 What runs on the device

The Chi.Bio device holds up to eight reactors in numbered slots. One
computer controls all of them. ChiBioSquared runs on it as a few cooperating
programs; you rarely need to think about them, but their names show up in
the web interface:

| Program | What it does |
|---|---|
| HAL (`chibio-hal`) | The only program that touches the hardware. It enforces the safety limits (temperature, pump run times, stirrer start-up). |
| Reactor process (`chibio-reactor`) | One per reactor. Runs the controllers (scripts) of that reactor and records its data. |
| Supervisor (`chibio-supervisor`) | Starts and watches the others and keeps the clock state. |
| Datalogger (`chibio-datalogger`) | Writes the data of all reactors to the experiment's database, once a minute (section 5.1). |
| Manager (`chibio-manager`) | Owns the experiments (create, end, add a reactor, names, notes) and is the only program the web interface and `chibioctl` talk to. |
| Web service (`chibio-web`) | Serves the web interface (port 5000 unless configured otherwise, section 8.4). |
| `chibioctl` | The command-line tool (section 3). |

The old (legacy) Python software and this software must never run at the
same time; the two systemd units conflict on purpose, so starting one stops
the other. The OS image (section 8.5) contains no legacy software.

### 1.2 Concepts

**Reactor, slot and device ID.** A *slot* is a place on the device (`M0`,
`M1`, ...). Every reactor board carries its own permanent *device ID*. The
software identifies a reactor by its device ID, so a reactor keeps its data
and identity if you plug it into another slot. The slot is shown for
orientation only. You can also give a reactor a readable *name* (for example
"Strain A"); names belong to an experiment (section 2.5).

**Experiment.** An experiment is one run of the device: it has a name, a
start time, optional notes, and a set of reactors that took part. Everything
that is recorded belongs to the current experiment. There is at most one
current experiment at a time. Ending it is final: its data stays available
for export, but it cannot be resumed.

**Joining a reactor to an experiment.** A reactor takes part in an
experiment only after you *add* it (the web interface says "Add to
experiment", `chibioctl` says `join`). At that moment you choose which
control scripts the reactor gets for this experiment. More can be added
later, but none can ever be removed (section 2.7); a script you no longer
want is switched off. A reactor can be added at any time while the experiment
runs, and it stays in the experiment until the experiment ends. A reactor
that is not in an experiment can still be used by hand (manual control).

**Controllers (control scripts).** The things that actually run the culture
are small programs called control scripts, shown as *controllers* in the
web interface. The standard ones are:

* *Thermostat*: keeps the culture at a temperature (heater).
* *Chemostat*: stirs, and once a minute pumps at the given rates.
* *OD*: measures the optical density (OD) once a minute, after its
  calibration.
* *Turbidostat*: keeps the OD at a target by setting the chemostat's pump
  rates.
* *Zigzag*: estimates the growth rate by moving the turbidostat's target.
* *Fluorescence*: measures the fluorescence.

*Legacy control* is an alternative to all of them (section 4).

All controllers of a reactor are *switched off* when the reactor joins. You
switch each on or off as needed. A controller that is on *owns* the outputs
it drives (for example the chemostat owns the stirrer and pumps 1 and 2); while
it owns an output nobody else can write it, not even by hand. Switching a
controller off puts its outputs in their safe state (heater off, pumps and
stirrer stopped). Switching a controller off and on again is harmless.

**Options and measured values.** Each controller has *options* (settings
you may change, for example the OD target or the temperature target) and
*measured values* (what it reports, for example the OD). Options can be changed while the controller is on or off; a running
controller picks the change up at its next run. Some values are also
recorded into the experiment's data (section 5).

**Manual control.** On a reactor's Manual tab you can run the stirrer,
pumps and LEDs directly and take single measurements. Manual control is
for filling, cleaning and checking. Outputs you set by hand are *released*
(put in their safe state) when you press Release or All off, and
automatically about 10 seconds after you close the page (section 7).

**Calibration.** Optical density is computed from a raw laser reading and a
*zero*: the raw reading of a vial that holds only medium. The OD
controller finds that zero when you press *Calibrate*. Each experiment
starts uncalibrated, and there is no OD until the calibration is done.

**Run state, device state, process state.** Three independent things are
shown as badges:

* *Process*: whether the reactor's program is running (System page).
* *Device*: the hardware state: `ready`, `absent` (not found in any slot),
  or `faulted` (present but unusable).
* *Run state*: `waiting for reactor`, `idle` (not in an experiment),
  `joined` (in the experiment) or `paused` (joined, but the device is
  absent or faulted; see section 7).

**Alerts.** The reactor reports problems with its device as short
messages: a locked heater, and a run paused because the device is absent
or faulted or the HAL is down. An alert goes away by itself once its cause
does. The reactor's card on the Dashboard shows the latest two. A
controller's failed run is not an alert: it shows on the controller
(section 2.7).

**Clock confirmation.** The device has no battery-backed clock. After a
power-up its time is wrong until it synchronises over the network (NTP) or
someone confirms it. Until then the real (clock) times of new data are not
known yet; experiment time is unaffected (section 6).

**Heater lock.** If the culture gets too hot the hardware layer switches
the heater off and refuses to heat again until the temperature has dropped
(section 7).

### 1.3 A typical session

```mermaid
flowchart TD
    A[New experiment] --> B[Add each reactor<br/>Setup tab: choose scripts]
    B --> C[Fill vial with blank medium<br/>switch Thermostat on]
    C --> D[Switch Chemostat and OD on,<br/>press Calibrate]
    D --> E{Calibrated?}
    E -- no, wait --> E
    E -- yes --> F[Inoculate the vial<br/>switch Turbidostat on]
    F --> G[Monitor on the Dashboard<br/>and the reactor's Dashboard]
    G --> G
    G --> H[End experiment]
    H --> I[Experiments page:<br/>download data, edit notes]
```

## 2. The web interface

### 2.1 Opening it

Open `http://<device-address>:5000/` in a browser on any computer in the
same network. The web service listens on all addresses, by default on port
5000; an installation may choose another port in `/etc/default/chibiosq`
(section 8.4), for example port 80, the HTTP default, where the address is
just `http://<device-address>/`. There is
no login: anyone who can reach the port can control the reactors, so keep
the device on a trusted network.

The page needs a modern browser with JavaScript. It keeps one live
connection to the device and updates itself; if the connection drops the top
bar shows "Connection lost - reconnecting..." and the page recovers by
itself. The web service can be restarted without affecting running
experiments.

The control stack and the web service are two systemd units,
`chibiosq.service` and `chibiosq-web.service`. Both start at boot.

### 2.2 The top bar and navigation

The bar at the top is on every page:

| Element | Meaning |
|---|---|
| Chi.Bio logo | Goes to the Dashboard. |
| Dashboard, Reactors, Variables, Experiments, System | The main pages. |
| Experiment name, age, **End experiment** | The current experiment. Click the name to open the Experiments page. |
| "No experiment" and **New experiment** | Shown instead when there is no current experiment. |
| Clock badge | "Clock synced" or "Clock confirmed" (green), or the button **Clock unconfirmed - confirm** (section 6). |
| System badge | "System OK", "HAL unhealthy", "HAL down", "N process(es) down", "N warning(s)" (for example a join not confirmed, or the datalogger's commits failing; listed under Warnings on the System page), "Manager unreachable" or "Datalogger unreachable". Click for the System page. |
| "Connecting..." / "Connection lost" | State of the live connection. |

The Reactors page lists the reactors on the left (by name, or "Reactor M0"
if one has none). Click one to show it on the right.

### 2.3 Dashboard

The Dashboard shows one card per reactor and a one-line summary ("3
reactors"). Problems appear as coloured banners above the cards:

* the reactor process does not respond,
* the device is faulted or absent,
* the reactor is paused (with the reason),
* the last run of a controller (script) failed, with its error message. This
  is a diagnostic: the controller stays on and is run again at its next
  event; the banner disappears after its next successful run. A controller
  that cannot work keeps showing it; switch it off if you want it to stop.

Each card shows the reactor's name and slot, badges for its device and run
state, the culture temperature and the values that the controllers choose
for the overview (with the standard ones: OD, OD target and temperature
target), small trend lines of the measured ones (the last 6 hours), a dot per controller
(green: on, red: its last run failed), the last two alerts and, at the
bottom, the controllers' status lines (with the standard ones: the OD
calibration status). Clicking a card opens the reactor; a reactor that is not in the
experiment opens its Setup tab and says "Not in the experiment".

Note: until the OD controller has produced its first value, the OD shows its
default (0.000; see Troubleshooting).

If no reactor is found the Dashboard says so and offers **System -> Rescan**
(section 2.12).

### 2.4 Starting an experiment

1. Click **New experiment** in the top bar (or on the Experiments page).
2. Enter a *name* (1 to 200 characters). The folder name on disk is derived
   from it. Notes can be added later on the Experiments page.
3. Choose the *reactors* to include (all are ticked).
4. Choose the *controllers*: all reactors ticked get them. They are also
   the default for reactors added later, which can still get others
   (section 2.5). A reactor can be given more controllers while the
   experiment runs, but never fewer (section 2.7).
5. If the clock is not trusted the dialog warns that the browser's time
   will be used to set the device's clock, shows the browser time next to
   the device time, and the button reads **Set the clock and create**:
   creating the experiment then sets the device clock to your browser's
   time (section 6). Check that your computer's clock is right first. Otherwise the button
   reads **Create**.

An experiment can only be created while no other is current. A new
experiment has only the reactors ticked here; their controllers are all off.

### 2.5 Adding a reactor to the experiment (Setup tab)

Open the reactor on the Reactors page, then **Setup**.

* Without a current experiment the tab sends you to the Experiments page.
* Otherwise it lists the available controllers as check boxes: a *Standard set*
  (Thermostat, Chemostat, OD, Turbidostat, Zigzag, Fluorescence) and *More
  controllers* (Legacy control, Pump 3 and Pump 4 (manual), Stirring
  monitor, and any script you added, section 4). A controller whose script does not load shows its error and cannot be selected.
  Those chosen when the experiment was created are preselected.
* The backend checks the selection as you tick: errors (for example a
  script that needs another script that is not selected) block the button;
  warnings (for example two scripts that drive the same output: only one of
  them can be on at a time) are shown but do not block.
* **Add to experiment** asks for confirmation. This is done once per
  experiment. More controllers can be added later on the Controllers tab
  (section 2.7), none removed. All start switched off, and the page moves
  on to the Controllers tab.

After joining, the Setup tab shows the reactor's controllers and the script
of each.

*Rename.* The **Rename** button in the reactor's header sets a readable name
(up to 40 characters; empty means "use the slot"). The name is stored with
the experiment, so it needs a current experiment. The Experiments page also
has a name field per reactor.

### 2.6 Calibrating the OD

The calibration finds the zero of the OD scale for this reactor in this
experiment. Do it with the vial and the medium you will use.

1. Fill the vial with sterile medium and put it in.
2. On the **Controllers** tab set the Thermostat's *Target temperature*, and
   switch Thermostat, Chemostat and OD on.
3. If what is in the vial does not have the OD 0, enter its OD under *True OD
   in the vial* of the OD controller. Press **Calibrate**.
4. Wait until the OD controller shows *Calibrated*. Its *OD status* says what it
   is waiting for: first the temperature (within 0.5 C of the target for
   three readings in a row, about 1.5 minutes; section 4.2), then 20
   readings, one per minute, that are precise enough and do not drift.
   That takes at least 20 minutes after the temperature has settled.
5. Inoculate the vial.

Switch the OD controller off to cancel a calibration. You can calibrate again
at any time, with the true OD of what is in the vial then; the turbidostat
does not pump meanwhile.

Before the calibration the OD controller still measures every cycle: its
*Raw reading* (advanced) is there from the start, only the OD is not.

### 2.7 Controllers tab: switching controllers on and setting options

The Controllers tab lists the scripts on the left, below the reactors, each with its state badge;
a green edge marks those that are on. Click one to show its panel; choosing
another reactor keeps that controller selected if the reactor has it. The
panel has:

* the script's title and name, its state badge, and an on/off switch,
* its *options* as input fields (numbers, tick boxes, drop-down lists), with
  unit, allowed range and a short description; changes are written when you
  leave the field or press Enter,
* buttons for its actions (for example **Calibrate** of the OD controller);
  they work only while the controller is on,
* *measured values* as a read-only table (for example "At target" for the
  thermostat),
* an **Advanced** section for rarely changed options.

*Adding a controller.* **Add controller** (top right) lists the scripts of
the experiment that this reactor does not have yet: the copy of the script
library made when the experiment was created (scripts added to the library
later are not offered). **Add** asks for confirmation; the controller is
added switched off and selected, and the controllers that are on go on as
they are. Set its options, then switch it on. The backend checks it with
the reactor's other controllers as when the reactor was added: if it needs
a controller the reactor does not have, it is refused with that message.
A controller once added stays for the rest of the experiment (switch it
off if you don't need it; it cannot be removed), also after a restart of
the reactor. From the command line: `chibioctl reactor <id> add-script
std/zigzag.rhai`.

The state badge shows the script's state: `inactive` (off) or `on` (its
tooltip says whether it is waiting for its next event or running a
handler). When the last run of a controller failed
(an error, or it took longer than allowed) the panel shows the error message
in a banner. This is only a notice: the controller stays on, keeps its
outputs and is run again at its next event; the banner goes away after its
next successful run. If a controller keeps failing and should stop, switch
it off. In the rare case that a controller gets stuck for good, the reactor
process saves its data and restarts itself; the experiment resumes where it
was (the controllers that were on are on again).

**All off** (top of the tab) switches every controller off and puts all
outputs in their safe state; the reactor stays in the experiment.

Setting up a typical turbidostat:

1. Thermostat: set *Target temperature* (default 37 C; see section 7 for
   the limit), switch on.
2. Calibrate (section 2.6).
3. Inoculate. Turbidostat: *OD target*, *Culture volume*; switch on.

The options of the standard controllers are described in section 4.

### 2.8 Dashboard: watching a reactor

The Dashboard tab (the default) shows:

* the current values: those of the reactor's card on the Dashboard,
  the internal and external temperature, stirring and the experiment time,
  with the controllers' status lines below them. The temperatures are
  those of the last measurement: the Thermostat measures every 30 seconds
  while it is on, **Measure > Temperatures** at any time; nothing else
  measures them, so a reactor without such a controller shows none;
* the attached controllers, each with its state badge (section 2.7); click one
  to go to its panel on the Controllers tab. A banner shows the error if a
  controller's last run failed;
* range buttons **Last hour**, **Last 6 h**, **Last 24 h**, **Whole run**
  (times are experiment time, hours from the start). Drag across a chart to
  zoom in; the view then stays where it is until **Reset zoom**, which goes
  back and follows "now" again;
* charts: *Temperature* and *Heater*, and those of the attached controllers,
  for example *OD* (with target) and *Pumps*. A chart appears once its
  values have been recorded.

The chart data come from the experiment's records: older data is averaged
into buckets, the newest values are live. The charts are over experiment
time, which does not depend on the clock (section 6).

### 2.9 Manual control (Manual tab)

Use this tab to fill and clean the vial, test a pump or LED, or take a
measurement. It works whether or not the reactor is in an experiment. Its
sections are listed on the left, below the reactors; a green edge and the
badge *on* mark those with an output that is on.

* **Fill & clean**: *Stirring* (**Off**, a *Level* field, 0.5 unless you
  change it, and **On**, which starts the stirrer at that level; Enter in
  the field does the same), *Pump 1 (feed)* and *Pump 2 (waste)*
  (Forward, Reverse, Stop).
* **Pumps 3 & 4** (Forward, Reverse, Stop, like pumps 1 and 2).
* **LEDs** (White (virtual), LED A to I), each with a level field that is
  written when you press Enter or leave the field.
* **Measure**: *Temperatures*, *Measure OD* (shows the raw reading, not
  an OD), *Measure spectrum* (gain and steps), *Measure FP* (fluorescence:
  LED, up to three bands, gain; shows the counts of each band; the LED is on
  only briefly).

Rules you will notice:

* Each output shows who holds it: *free*, *controlled by <script>* (locked;
  switch that controller off first on the Controllers tab), *manual (this
  page)* or *manual (another page)*.
* Outputs you set belong to this browser page until you press **Release**
  (per output) or **All off** (all of them). The heater, UV and laser have
  no controls here.
* **Outputs are released when the page closes.** The page keeps its manual
  session alive while it is open. If you close the tab, lose the network or
  the browser crashes, the reactor puts the outputs in their safe state about
  10 seconds later (a pump finishes the run it is in; the stirrer and LEDs
  go off). A pump left running by hand never runs on indefinitely.
* Stirring starts with a short spin-up burst; normal use is 0.5.

### 2.10 Experiments page

The page lists the current experiment and past ones.

*Current experiment card*: name, creation time, age, folder name, clock state
at creation, **End experiment**, an editable *Notes* box (**Save** or
Ctrl+Enter), **Download data**, and a table of its reactors
with the name in this experiment (**Save**).

*Past experiments*: name, created, ended, duration, number of reactors,
**Download data**, and **View** to read and edit the notes. Notes of past
experiments can still be edited.
**Delete** deletes a past experiment with all its data, for good; to confirm,
type "yes, delete the experiment". Download the data first.

An experiment that was cut off while it was being created or ended (a
crash or power cut at the wrong moment) is never repaired by itself.
`chibioctl experiment list` shows each experiment's *condition*:
`complete`, `current`, `half_created` or `half_ended`. A *half-created*
experiment (it never became current) can be deleted with **Delete**. A
*half-ended* one is still current: **End experiment** again finishes the
end. Data already written is kept in both cases.

Click a past experiment's name, or **Details** on the current one, to see
each reactor's scripts: when they were on, their settings, all their other
variables and their source. The values are the last saved ones: the final ones of an ended
experiment, up to a minute old in a running one.

### 2.11 Ending an experiment

Click **End experiment** (top bar or Experiments page). The dialog lists the
reactors that are part of it and warns about reactors with controllers on:
they are switched off and their outputs go safe. To confirm, type
"yes, end experiment". Ending cannot be undone;
data stays available for export. If the end is cut off (for example the
device loses power meanwhile), the experiment stays current and shows as
half-ended; click **End experiment** again to finish it. Afterwards all reactors are idle (not in an
experiment) and you may start a new experiment.

There is no pause button. A reactor pauses by itself when its device is
absent or faulted and resumes by itself when the device is back
(section 7). To stop regulating without ending, switch the controllers off
(**All off**).

The reactor's phases as the web interface names them:

```mermaid
stateDiagram-v2
    state "waiting for reactor" as waiting
    [*] --> waiting: reactor process starts
    waiting --> idle: device ready, not in an experiment
    waiting --> joined: device ready, resumes the experiment
    idle --> joined: Add to experiment
    joined --> paused: device absent or faulted
    paused --> joined: device ready again
    joined --> idle: End experiment
    paused --> waiting: End experiment
```

Within *joined*, each controller is independently inactive or on.

### 2.11a Variables page: what is recorded

Only *recorded* variables get a history, and only a history can be plotted
or exported (section 5.2). Which variables are recorded is normally decided
by the controllers: each one declares it. The **Variables** page lets you
change that while the experiment runs, when you want data a controller does
not keep by itself — the spread of the OD readings, say, or a raw reading
you want to look at afterwards.

The page has one row per variable of the current experiment, with a column
per reactor showing its current value:

* A **red dot** next to a value means that reactor is recording the
  variable. No dot, no history.
* The two buttons left of the first value column record (●) and stop
  recording (■) the variable on every reactor of the experiment that has it.
* A dash instead of a value means that reactor has no such variable — the
  reactors may run different controllers, or different versions of one.

The dots only change once the reactors have actually applied it, so what
you see is what is being recorded, not what was asked for. A variable whose
controller declares it recorded cannot be switched off: pressing ■ on it
leaves the dots as they are and says that no reactor took it.

Recording starts with the variable's current value, so a variable you
switch on has one row from that moment, not only from its next change. Data
from *before* you switched it on does not exist and cannot be recovered —
if a variable may matter, switch it on early. Switching recording off keeps
what was already recorded.

The setting belongs to the experiment and survives a restart of a reactor.
A reactor that joins later, and a controller added later, start recording
whatever is already recorded on another reactor, so the reactors stay
comparable.

### 2.12 System page

The System page has its own tabs on the left: **Health** (below),
**Default Settings** (section 2.12a) and **Log** (section 2.13).

**Health** is for the health of the device itself.

| Card | Shows |
|---|---|
| HAL | *healthy* or *unhealthy*, the bus state and its counters (multiplexer resets, transient errors, failed bursts; how long the bus has been unusable and the last bus error, while there is one) and *Watchdog* (kicking, not kicking or disabled, with the number of kicks). The backend, the version and the safety limits are not here: `chibioctl hal hal-info` shows them (section 3.2). |
| Clock | Device time, NTP state, last confirmation and a **Confirm time** button. |
| Slots | For each slot: empty, a device ID (with the reactor's name), "duplicate ID" or "unidentified". When a hardware operation does not return, the HAL card goes *unhealthy*. |
| Processes | The HAL, datalogger, manager and reactor processes with their state (`running`, `starting`, `restarting (attempt n, in x s)`, `stopped`) and a **Restart** button per reactor. A restart stops that reactor's running scripts and restores them afterwards. |
| Actions | **Rescan slots** (up to 35 s, finds newly plugged-in reactors; the device is also rescanned every minute by itself), **Reset fault** for each faulted reactor and **Reset heater lock** for each locked reactor (section 7). |

Banners at the top say when the HAL is down.

### 2.12a Default settings (System → Default Settings)

Settings you use in every experiment, such as *Flow rate when pumping*
or *Idle stirring level* of the chemostat, can be given **system
defaults**: every new experiment then starts each reactor's controllers
with these values instead of the controllers' own defaults.

The page is one table with a row for each option of every controller in
the script directory (section 4.1): *Script*, *Variable*, *Label*, *Set
default* and *Default value*. An unticked row shows the controller's own
default, greyed. Tick *Set default* to make it a default (it starts at
the controller's own value) and enter a value of your own; it is saved
when you leave the field or press Enter. Untick it to go back to the
controller's default. A value outside the option's range or choices is
refused.

* The system sets these values in each reactor when it starts in a new
  experiment, as if you had set them on the Controllers tab (section
  2.7), where you can still change them. A reactor added to the
  experiment later gets the defaults as they are then.
* Changing the defaults never affects a reactor that runs already.
* A controller added to a running reactor later (section 2.7) starts with
  its own defaults.
* A value that no longer fits a controller (its script was changed after
  the default was set) is skipped, with a warning in the log.
* There are no defaults per reactor: a value set here applies to every
  reactor.
* `chibioctl defaults` does the same from the shell (section 3.2).

### 2.13 Log (System → Log)

The Log tab of the System page shows the system log (the journal), newest entries on top:
time, level, process, reactor, script and message. Errors are shown on a
red background, warnings on a yellow one; long messages wrap.

| Control | Effect |
|---|---|
| Show | **Chi.Bio only** (the Chi.Bio services) or **Whole system** (every service on the device, the kernel included). |
| Level | All levels, or info, notice, warnings or errors and above. |
| Process | One process: `chibio-reactor`, `chibio-hal`, `chibio-supervisor`, `chibio-datalogger`, `chibio-manager`, `chibio-web`, or another one (`sshd`, `kernel`, a unit such as `ssh.service`). Type or pick. |
| Reactor, Script | Entries of one reactor (its device ID; pick by name) or one script. |
| Message contains | Entries whose message contains the text. |
| Follow | New entries appear at the top as they come. |
| Details | The entries' other fields (source location, handler, …) under the message. |
| Load older | The next 200 older entries; "Start of the log" when there are no more. |

Each reactor has a **Log** tab with the same view, limited to that
reactor. The view keeps the newest 5000 entries; beyond that, the oldest
go (change a filter to page back again).

## 3. chibioctl

`chibioctl` is the command-line tool for the same tasks, run in a shell on
the device. It talks to the manager through its sockets (it reads what the
web interface shows, from the same place). Use it for scripting, for work
over ssh without a browser, and for the few things only it can do (section
3.4).

### 3.1 Basics

```sh
chibioctl status
```

* `--socket-dir DIR` (or the environment variable `CHIBIO_SOCKET_DIR`):
  where the programs' sockets are. The default is
  `/run/chibio`, which the systemd units use.
* `--json`: machine-readable output for any command that prints a result.
* `--offline` (with `--data-dir DIR`, or `CHIBIO_DATA_DIR`): without the
  running system, read the data directory directly: `export`, `db query`,
  `experiment list`, `experiment state`, `experiment history` and
  `reactor DEV records|history` (a device ID as `DEV`). Refused while the
  system runs.
* `--help` after any command lists its options.

A `<DEV>` argument names a reactor by slot (`M0`), device ID, or by its
readable name in the current experiment. Durations are written like `90s`,
`30m`, `6h`, times as epoch milliseconds or `2026-12-09T12:00:00Z`.
Variables are written `namespace.name`, for example `turbidostat.target`,
those of the device `hw.group.name`, for example `hw.stir.level`.
Values are parsed as `true`/`false`, integer, number or text.

### 3.2 Commands

**Overview and system**

| Command | Does | Example |
|---|---|---|
| `status` | HAL, clock, experiment and reactors in one view | `chibioctl status` |
| `state [DEV] [--prefix P]` | The live values as the system holds them: a reactor's (`status/`, `var/`, `script/…`) or, without `DEV`, the system's (`hal/`, `system/`, `datalogger/`) | `chibioctl state M0 --prefix var/od` |
| `watch [DEV ...] [--prefix P] [--once]` | Print the live values as they change | `chibioctl watch M0 --prefix var/od` |
| `record [list [--all]]` | The variables the experiment records and the reactors recording each (`--all`: every variable) | `chibioctl record list` |
| `record on\|off VAR` | Record a variable, or stop; prints the reactors it was applied on. A variable its controller declares recorded cannot be switched off (section 2.11a) | `chibioctl record on od.spread` |
| `rescan` | Rescan the slots now (new devices get a process) | `chibioctl rescan` |
| `time status` | Clock trust, NTP state, last confirmation | `chibioctl time status` |
| `time confirm TIME` | Confirm the clock (section 6) | `chibioctl time confirm $(date +%s%3N)` |
| `defaults [list] [--all]` | The system defaults of controller options (section 2.12a); `--all`: every option, with the controller's own default | `chibioctl defaults list --all` |
| `defaults get NAME` / `defaults set NAME VALUE` / `defaults unset NAME` | Show, set or remove a system default; it applies to reactors that start in an experiment from then on | `chibioctl defaults set chemostat.flow 3.5` |

**Experiments** (`experiment`, alias `exp`)

| Command | Does | Example |
|---|---|---|
| `experiment create NAME [--confirm-time TIME]` | Start an experiment (needs a trusted clock, or `--confirm-time`) | `chibioctl exp create "Growth curve"` |
| `experiment current` | Show the current experiment | `chibioctl exp current` |
| `experiment list` | All experiments, newest first, with their condition | `chibioctl exp list` |
| `experiment state [--experiment FOLDER]` | The members, their scripts and stored state (JSON) | `chibioctl exp state` |
| `experiment end` | End the current experiment (switches every controller off) | `chibioctl exp end` |
| `experiment notes [TEXT] [--file PATH] [--clear] [--experiment FOLDER]` | Show or set notes (`--file -` reads stdin) | `chibioctl exp notes "LB, 37 C"` |
| `experiment name DEV NAME` / `--clear` | Name a reactor in the current experiment | `chibioctl exp name M0 "Strain A"` |
| `experiment history DEV --names VAR ... [--experiment FOLDER] [--from S] [--to S] [--max-points N]` | Min, mean, max per time bucket of recorded variables (works for ended experiments); `--max-points` is the number of buckets, 500 by default | `chibioctl exp history M0 --names od.value` |

**One reactor** (`reactor <DEV> ...`)

| Command | Does | Example |
|---|---|---|
| `status` | Lifecycle phase and the reactor's `status/` values: HAL state, heater lock, scripts with state and last error, alerts; and the manager's join status: the experiment it joined, the last join error, retries | `chibioctl reactor M0 status` |
| `vars [--all] [--prefix P]` | Variables with value, unit, kind and owner | `chibioctl reactor M0 vars --prefix od` |
| `join [--std] [--script NAME=PATH] [--config FILE]` | Add the reactor to the current experiment (the system then starts it). Without options: the standard set (thermostat, chemostat, od, turbidostat, zigzag, fluorescence). `PATH` names a script of the experiment's copy of the script directory (`std/od.rhai`, section 4.1) | `chibioctl reactor M0 join --std` |
| `add-script PATH [--name NAME]` | Add a controller to the reactor while it runs in the experiment, switched off (section 2.7). `PATH` names a script of the experiment's copy (`std/zigzag.rhai`); the name is the file's stem unless given | `chibioctl reactor M0 add-script std/zigzag.rhai` |
| `set NAME VALUE` | Change one of a controller's options; the value `true` presses one of its buttons (`set od.calibrate true`) | `chibioctl reactor M0 set turbidostat.target 0.6` |
| `activate SCRIPT` / `deactivate SCRIPT` | Switch a controller on or off | `chibioctl reactor M0 activate thermostat` |
| `all-off` | Switch every controller off | `chibioctl reactor M0 all-off` |
| `measure temps` / `measure od [N]` | One measurement (N laser readings, 1 to 10) | `chibioctl reactor M0 measure od` |
| `history --names VAR ...` | Like `experiment history`, for the live run | `chibioctl reactor M0 history --names od.value --from 3600` |
| `records [--tail] [--newest] [--before SEQ] [--after SEQ] [--follow] [--limit N] [--kind K] [--event E] [--source S] [--experiment FOLDER]` | The reactor's records: events and history rows (`--newest` lists the newest first, `--after` only those after a sequence number, `--follow` keeps printing new ones, `--experiment` reads another experiment) | `chibioctl reactor M0 records --tail --follow` |
| `restart` | Restart the reactor's process (through the supervisor) | `chibioctl reactor M0 restart` |

Manual control from the shell: `reactor <DEV> set hw.stir.level 0.5` writes a
*raw* variable (an output) in a manual session. The session ends about 10
seconds after the command returns, and the output goes safe. Add `--hold` to
keep it alive until Ctrl-C, which releases it:

```sh
chibioctl reactor M0 set hw.stir.level 0.5 --hold
```

`reactor <DEV> release SESSION RESOURCE` gives back a resource of a session
by hand (`--session ID` on `set` lets several commands share a session).

**Data**

| Command | Does | Example |
|---|---|---|
| `export PATH [--experiment FOLDER] [--device DEV]` | Write the experiment's data to `PATH` (`-`: standard output): the zip that **Download data** gives, or with `--device` that reactor's CSV file (section 5.2). Default: the current experiment, else the newest. With `--offline`: without the running system | `chibioctl export data.zip` |
| `db query SQL [--param JSON ...] [--experiment FOLDER]` | Run SQL on an experiment's database as given (read-write, no safeguards: for experts; a long query delays the datalogger's commits) | `chibioctl db query "select count(*) from records"` |

**Hardware diagnostics** (`hal ...`, passed on to the HAL by the manager)

| Command | Does |
|---|---|
| `hal devices` / `hal health` / `hal scan` | Devices with slot, state and LED version; HAL health as the supervisor publishes it; a scan |
| `hal hal-info` | Backend, version, start time and safety limits of the HAL |
| `hal info DEV` / `hal temps DEV` | A device's information; its three temperatures |
| `hal reprobe SLOT` | Probe one slot again |
| `hal all-off DEV` | Switch every output of a device off |
| `hal reset-fault DEV` / `hal reset-heater-lock DEV` | Same as the System page actions (section 7) |

### 3.3 A complete example

```sh
export CHIBIO_SOCKET_DIR=/run/chibio
chibioctl exp create "Growth curve"
chibioctl reactor M0 join                  # the standard set (section 3.2)
chibioctl reactor M0 set thermostat.target 35
chibioctl reactor M0 activate thermostat
chibioctl reactor M0 activate chemostat
chibioctl reactor M0 activate od
chibioctl reactor M0 set od.calibrate true # calibrates with the medium
chibioctl reactor M0 vars --prefix od      # wait for calibrated: true, then inoculate
chibioctl reactor M0 set turbidostat.target 0.6
chibioctl reactor M0 activate turbidostat
chibioctl reactor M0 history --names od.value
chibioctl exp end
chibioctl export data.zip
```

### 3.4 What only chibioctl can do

* **`script test FILE --sim DURATION`**: run a control script on the built-in
  simulator in virtual time, with no hardware, and print its records and
  failures. Exit code 1 if it failed. Options: `--name`, `--with-std`
  (attach the standard scripts), `--lib std/fluorescence.rhai` (more library
  scripts), `--script-dir`, `--init VAR=VALUE`, `--temp C`, `--seed N`,
  `--records N`. It runs `chibio-script-test`, installed next to
  `chibioctl`. See [controlscripts.md](controlscripts.md), "Testing a
  script".
* **`--offline`** reads (`export`, `db query`, `experiment state` …) with
  `--data-dir DIR`: work on a copy of the data directory on another
  machine, or on the device while the system is stopped. `experiment
  state` prints the saved controller state as JSON.
* **`sim inoculate DEV OD`**: set the OD of a *simulated* vial (works only
  against the simulator).
* **`sim snapshot DEV`**, **`fault inject TARGET KIND... | --json-spec J`**,
  **`fault clear [ID]`**, **`fault list`**: inspect the true state of a
  simulated reactor and inject faults into the simulated hardware (for
  testing; the real HAL refuses them). `fault inject --help` lists the
  kinds.
* Joining with a script of your own (`join --script NAME=PATH`, the file
  put into the script directory before the experiment was created) and a
  run configuration file (`--config`).
* Reading and following the raw data stream (`records`, `watch`).
* Setting variables that the web interface does not expose, such as
  `hw.led_v.scale`.

## 4. Control scripts in brief

A control script is a short text file (extension `.rhai`) that tells a
reactor what to do over time: read a sensor, decide, write an output. You do
not need to write one to run experiments; the standard set covers a
turbidostat or chemostat. How to write one is in
[controlscripts.md](controlscripts.md).

### 4.1 Where scripts live

The scripts the web interface offers are the `.rhai` files below two
directories of the device, searched up to three directory levels deep:

* the *system script directory*, with the scripts shipped with the software
  (`/usr/lib/chibiosq/scripts/` by default, `CHIBIO_SYSTEM_SCRIPT_DIR`
  in section 8.4);
* the *user script directory*, `scripts/` in the data directory
  (section 5.1), for your own scripts.

A script is named by its path below its directory, for example
`std/thermostat.rhai`. A path is looked up in the system script directory
first: a file of your own with the same path as a shipped one is not used
(the web interface does not list it). Shipped with the software:

| File | Controller |
|---|---|
| `std/thermostat.rhai` | Thermostat (standard set) |
| `std/chemostat.rhai` | Chemostat (standard set) |
| `std/od.rhai` | OD (standard set) |
| `std/turbidostat.rhai` | Turbidostat (standard set) |
| `std/zigzag.rhai` | Zigzag (standard set) |
| `std/fluorescence.rhai` | Fluorescence (standard set) |
| `std/legacy_control.rhai` | Legacy control |
| `std/pump3_manual.rhai`, `std/pump4_manual.rhai` | Pump 3 (manual), Pump 4 (manual) |
| `std/stirring_monitor.rhai` | Stirring monitor (watches whether the stir bar still turns; needs Chemostat and OD) |

To add a script of your own, copy a `.rhai` file anywhere under the user
script directory, for example `<data directory>/scripts/mine/pulse.rhai`. The file
name (without `.rhai`) becomes the script's name, so use lower-case
letters, digits and underscores, starting with a letter, at most 32
characters. The names the stack uses itself are refused (`state`,
`persist`, `info`, `manual`, `runtime`, `hal`, `global`, `experiment`,
`system`, `datalogger` and the device namespace). It then appears
under *More controllers* on the Setup tab of every reactor that has not joined
yet. When an experiment is created, the whole script directory is
copied into the experiment's folder (`scripts/`), and reactors run only
those copies: changing a file later does not affect experiments in
progress, and a script added to the directory after the experiment was
created is not available to it (create a new experiment to use it). Use `chibioctl script test` to try a new script on the simulator
first.

### 4.2 Thermostat

Keeps the culture at the target temperature with the heater: a PI controller that runs
every 30 seconds on the IR (culture) temperature. It reports *At target*
(`thermalized`) once the smoothed temperature was within 0.5 C of the
target for 3 readings in a row, and until the target changes, the thermostat
is switched off or there is no usable reading for 5 minutes. From a cold
start expect the culture to reach the target in about 7 minutes and to be at
target after about 15 minutes.

| Option | Meaning |
|---|---|
| Target temperature | Culture temperature, default 37 C, range 0 to 65 C. |

If the IR sensor gives no usable reading, the heater power decays to zero
over at most 25 minutes rather than staying on.

### 4.3 Chemostat

Once per cycle (by default every minute): the stirrer stops, 5 seconds later other controllers measure,
then pump 1 (medium) and pump 2 (waste) start together. Stirring resumes when pump 2
has finished. *Medium pump runs* can change when pump 1 runs (see the table). Pump 2 keeps running for a few seconds every cycle until 10 cycles after the last medium,
and every fifth cycle for 15 seconds, to keep its tubes clear.

So nothing is measured while the culture is stirred (except by the stirring
monitor, which measures the stirred culture on purpose), and no medium is pumped in while it is
being measured or stirred (unless *Medium pump runs*, or *Runs* of pumps 3 and 4, is
*stirring_after_wastepump* or *stirring_after_wastepump_splitdose*). How this is ensured is in
[controlscripts.md](controlscripts.md), section 10.9.

| Setting | Meaning |
|---|---|
| Stirring level | Default 0.9 (legacy: 0.5). |
| Idle stirring level | Default 0: the stirrer stops while the culture settles and is pumped, as in legacy. Above 0 it slows to this level instead (too slow for a vortex), so the stir bar never has to start from rest, which is when bars tend to get stuck. |
| Medium pump rate, waste pump rate | How much pumps 1 and 2 pump, in ml/min. Set them yourself for a chemostat; while the turbidostat is on, it sets them. If the waste pump rate is too low for the medium pump rate, the chemostat raises it (to 4 × the medium pump rate + 4.2 s of pumping per cycle), so that the waste pump keeps up. The rates are not limited, but keep the waste pump below about 45 s per cycle (180 ml/min with the default settings; the medium pump below 40 ml/min): above that it does not finish in time, the culture is not stirred, and with a cycle of a minute the OD is measured while it pumps. |
| Medium pump runs | When pump 1 runs in each cycle. *settled_while_wastepump* (default, as in legacy): together with pump 2. *settled_before_wastepump*: first; pump 2 starts once it is done, so it may remove less of the fresh medium, but the vial holds one dose more for a while, and if pump 2 then fails, the medium stays in. *stirring_after_wastepump*: once the culture is stirred again after pump 2 (5 s after the stirrer starts), so the medium mixes in at once; the stirring monitor then measures while it runs. *stirring_after_wastepump_splitdose*: from then on, but split into sub-doses spread over the stirring phase, at least 3 s apart, the last ending 5 s before the next stop; doses too small to split (below 2 × *Shortest sub-dose*) or a stirring phase too short for two sub-doses: one run, as with *stirring_after_wastepump*. A sub-dose that would end after the stirrer stops (after a pause) is skipped, with a warning. |
| Shortest sub-dose | With *stirring_after_wastepump_splitdose*: the shortest run a dose is split into (default 0.33 s). |
| Cycle time | How often to measure and pump, in whole minutes (default 1). With a longer cycle the pumps run less often, and for longer. |
| Flow rate when pumping | What a pump delivers while it runs (default 4 ml/s). To measure it, run a pump from the Manual tab for a known time into a measuring cylinder. |
| Stirring override (Advanced) | Used by the stirring monitor to pulse the stirrer; −1 (off) otherwise. It has an effect only while the monitor measures. |

**Pumps 3 and 4.** The controllers *Pump 3 (manual)* and *Pump 4 (manual)*
(under *More controllers*; they need the chemostat) run their pump for a fixed
time in every cycle. *On time per cycle* is in seconds (0, the default: the pump stays off; at
most 300). *Runs* has the same choices as the chemostat's *Medium pump runs*:
together with pump 2 (default), before it (pump 2 then waits until all pumps
that run before it are done), or once the culture is stirred again, in one run
or split over the stirring phase (with its own *Shortest sub-dose*). Pumps that
run in the same phase run at the same time. At the default flow of 4 ml/s, 1 s per one-minute cycle is about
4 ml/min.

### 4.4 OD

Measures the OD once per chemostat cycle, one minute by default (the mean of
4 laser readings); the OD is shown
once it is calibrated (button *Calibrate*, section 2.6), the raw reading
from the start. Needs the chemostat and the
thermostat. Options: *True OD in the vial* (default 0), and in *Advanced*: *Maximal error* (0.01), *Maximal drift/min* (0.001) and
*Readings taken for calibration* (20). *Drifting* shows whether the readings
change significantly (p < 0.01); calibration goes on while they do. The result of the calibration lives for the
whole experiment, including restarts.

### 4.5 Turbidostat

Holds the OD at the *OD target* (default 0.5) by setting the chemostat's pump
rates after every OD measurement. Needs the chemostat and the OD. *Culture
volume* sizes the pump rate. *Dose limit* is the most medium it pumps per
cycle (at most and by default 5 ml), in case the OD is wrong; lower it to
limit the dilution rate (dose limit ÷ culture volume per cycle). While it is on, you
cannot change the chemostat's pump rates; when you switch it off, they go back
to what they were before (normally 0, i.e. no pumping).

### 4.6 Zigzag and Fluorescence

* **Zigzag** estimates the growth rate. It moves the turbidostat's OD target
  so that the OD rises and falls around its own *OD target*: the culture
  grows undisturbed to just above it (by the *Width*), then it is diluted to
  just below. The estimate (*Growth rate*, per hour) starts at 2 and follows
  the culture only slowly, so it needs a few hours. While it is on,
  you cannot change the turbidostat's OD target; afterwards that is what it was before.
* **Fluorescence** measures one fluorescence channel once per chemostat
  cycle, one minute by default. The
  settings are in the script; copy and edit it for another channel.

### 4.7 Legacy control

Does what the legacy software did, in one controller: thermostat, OD
regulation, chemostat, zigzag, light and fluorescence. It replaces all the
others, and cannot run together with the thermostat or the chemostat.

Switching it on is legacy's "Experiment start", switching it off "Experiment
stop". Every minute the stirrer stops, 5 seconds later it measures, then the
pumps run, then the stirrer starts again.

| Option | Meaning |
|---|---|
| Thermostat, Target temperature | Heats to the target. On by default, 37 C. |
| OD regulation, OD target, Culture volume | The turbidostat. Off by default; the pumps are then off. |
| Chemostat, Chemostat pump 1 rate | Pumps at a fixed rate instead. Needs *OD regulation* on too. Keep the rate below 0.23: above that the waste pump needs longer than a minute, and above 0.25 it does not keep up. |
| Zigzag, Zigzag width | Lets the OD rise and fall around the target, and estimates the growth rate. |
| Stirring level | Default 0.5. |
| Calibrate: OD now in the vial | With a medium of known OD in the vial, wait for a measurement, then enter that OD here. Before that the ODs are wrong. |
| Light, LED, Intensity | Switches an LED on from each measurement to the end of the minute. |
| FP 1 to FP 3 | Up to three fluorescence measurements: LED, bands and gain. |

If an OD measurement fails, it shows an OD of about 14, as the legacy software did.

## 5. Data and export

### 5.1 Where data is stored

Everything lives under the data directory, `/var/lib/chibiosq` on the
device unless configured otherwise (`CHIBIO_DATA_DIR`, section 8.4):

```
/var/lib/chibiosq/
  state/current_experiment.json      which experiment is current
  state/time_confirmation.json       a clock confirmation of this boot
  state/defaults.json                the default settings (section 2.12a)
  experiments/
    2026-12-08T15-30-00_growth-curve/   creation time (UTC) and the name
      experiment.sqlite                 the experiment's database
      scripts/                          copy of the script directory, made at creation
  scripts/                              the user script directory (section 4.1)
```

The experiment folder name is the creation time in UTC plus the experiment
name with unusual characters replaced by `-` (at most 64 characters); a
number is appended if the name is taken. Everything about an experiment is
in its folder: the database file holds the run configuration of each
reactor, the data records, the saved controller state (checkpoints) and
the notes; `scripts/` holds the scripts the reactors run (their hashes are
in the database). A reactor whose copied script is missing or was changed
refuses to join or, after a restart, to resume (the error shows in its
join status: `chibioctl reactor <dev> status`). Data is
committed about once a minute (all reactors together, by the datalogger):
the data of the last minute can be lost in a power cut or when the
datalogger crashes. When a reactor's own process crashes, only about the
last second is lost.

### 5.2 CSV export

Export with **Download data** on the Experiments page or with
`chibioctl export`. Both give the same zip archive: one CSV file per
reactor, `<name>.csv`, named after the reactor's name in the experiment (or
its device ID; if two reactors have the same name, the later files get
`-<device id>` appended), `settings.json` (the experiment's notes, and for
each reactor its scripts by path, when they were on, and all variables as
last saved, section 2.10) and the experiment's scripts under `scripts/`. A
script whose copy was changed after the creation is exported with a warning
comment on its first line; a missing one as a file holding only a comment
that says so. `chibioctl export --device DEV` gives one reactor's CSV file
instead. The data is sent while it is read, so the download starts at once
and nothing is written on the device.
It is safe while the experiment runs, but it reads the database only, so it
holds what is committed: up to one commit interval (a minute by default,
section 8.4) of the most recent data is not in it yet.

Each row is one moment at which at least one recorded value changed: a
controller's recorded values after one of its runs, or the reactor's
device values (temperatures, outputs; at most one row per second), in
experiment-time order. Values that did not change are repeated
from the earlier rows, so every row is complete; a value that has not been
recorded yet, or that has no value (a temperature not measured yet), is
empty. The columns, in order:

| Column | Meaning |
|---|---|
| `reactor` | Name of the reactor in the experiment, or its device ID |
| `device_id` | Permanent device ID |
| `seq` | Record number (increases by one per record, per reactor) |
| `time_utc` | Real (clock) time, ISO 8601 with milliseconds and `Z`; empty if it is not known (see below) |
| `t_real_ms` | The same as milliseconds since 1970 |
| `t_exp_s`, `t_exp_h` | Experiment time in seconds and in hours |
| `slot` | Slot at the time of recording |
| `source` | Who recorded the row: a script name, or the runtime |
| then one column per recorded value | Sorted by name; empty only before the value's first recording |

The value columns are variable names such as `hw.temp.ir`, `hw.temp.internal`,
`hw.temp.external`, `hw.heater.duty`, `hw.stir.level`,
`thermostat.target`, and the values the scripts record, written as
`<script>.<name>`, for example `od.value`, `od.raw`, `turbidostat.target`,
`chemostat.pump1_rate` and `chemostat.pump2_rate`.
Which columns exist depends on the controllers used. The format: comma
separated, decimal point, `\n` line ends, text in quotes where needed.

**Both times.** Every row has experiment time and real time. Real time is
exact for every boot of the controller in which the clock was synchronised
(NTP) or set at some point (any time before the next reboot). For a boot
in which it never was, the real times continue those of the boot before,
as if the controller had not been down (section 6).

### 5.3 Copying data off the device

Stream the export to your computer over `ssh`:

```sh
ssh root@<device> chibioctl export - > data.zip
ssh root@<device> chibioctl export --device M0 - | head
```

The database `experiment.sqlite` can be copied too. For an experiment that
is still running, do not copy the file by itself (a copy of a database in
use can be inconsistent); export CSV instead, or copy it after the
experiment has ended. A copied data directory can be exported on another
machine with `chibioctl --offline --data-dir DIR export data.zip`.

### 5.4 Reading the database yourself

The database is an SQLite file, readable with any SQLite tool of version
3.37 or newer (the device has no `sqlite3` program; use your own computer).
Open it read-only and keep transactions short and closed; a reader that
leaves a transaction open stops the write-ahead log from shrinking.

```sh
sqlite3 -readonly experiment.sqlite \
  "SELECT * FROM samples WHERE variable = 'od.value' ORDER BY device_id, seq;"
```

`samples` is a view with one row per change of a recorded value (fill
forward, as the CSV export does; a NULL value means the variable was
removed); like the CSV export it has experiment time (`t_exp`) and real
time (`t_real`, milliseconds since 1970). Never write to
the file: the datalogger and the manager rely on its contents (`chibioctl
db query` can write, without any safeguard: for experts only). The saved controller state is
compressed inside the database; `chibioctl experiment state` prints it readable.

## 6. Clock and time

**There is no usable clock at power-up.** The device has no battery-backed
clock, so after a boot its time is wrong until it synchronises over the
network (NTP) or you confirm it.

* **Synced**: NTP reports synchronisation. Nothing to do.
* **Confirmed**: you confirmed the time. The device's clock is then *set*
  to the time of your browser (or the value given to `chibioctl time
  confirm`), so check that it is correct.
* **Unconfirmed**: neither. The top bar shows **Clock unconfirmed -
  confirm**.

Confirm from the top-bar button (the dialog compares browser and device
time and offers **Use this browser's time**), from the System page's
**Confirm time**, while creating an experiment (section 2.4), or with
`chibioctl time confirm`. A confirmation only does something while the clock
is unconfirmed. A confirmation made by a user survives a restart of the
software, but not a reboot.

**What the clock affects.** A new experiment can only be created with a
trusted clock (hence "Confirm time and create"). Nothing else waits for the
clock: a running experiment continues through a power cut and a reboot even
while the clock is unconfirmed.

**Experiment time and real time.** The data stores *experiment time*: the
seconds since the experiment was created, the same for all its reactors
(a reactor added later starts at the experiment's current time). It
never goes back. If only the software restarts, experiment time includes
the downtime. After a reboot of the controller it continues from the
newest data stored before the reboot: the time the controller was off is
left out.

*Real time* (the clock time shown and exported next to it) is derived
from experiment time: for every boot of the controller the experiment
notes where it began, and the device fills in the clock time of that
instant as soon as the clock is trusted in that boot (NTP, or when you
set it), and again whenever the clock is set later in the boot; nothing
else in the data changes. If the clock is never trusted in a boot, that
boot's real times continue those of the boot before as if the controller
had not been down. Export again after the clock was set to get the
corrected times.

If NTP later corrects a user-confirmed clock by more than 2 seconds, the
step is logged and the real times of the current boot are corrected.

## 7. Safety behaviour the user should know

The hardware layer (the HAL) enforces the limits whatever a script or user
asks. Details are in [hal.md](hal.md), "Safety limits and actuator
envelope" and "Thermal interlock".

**Temperature limit.** The temperature target cannot be set above 65 C, in
the web interface, `chibioctl` or scripts alike. The heater cut-off is at
70 C.

**Over-temperature and the heater lock.** While the heater is on, the HAL
reads the IR temperature every 2 seconds. If three consecutive good readings
exceed the cut-off, the heater is switched off at once and *locked*: any
request to heat is refused. The lock clears by itself once the temperature
has fallen 2 C below the cut-off (68 C). If you need to
clear it earlier, use **Reset heater lock** on the System page
(or `chibioctl hal reset-heater-lock DEV`): it takes a fresh reading and
clears the lock only if the temperature allows; otherwise it changes nothing.
Find the cause (a stuck heater, a missing vial, a broken sensor) before
resetting. Restarting the HAL forgets the lock.

**The heater must keep being asked for.** A heater setting expires after at
most 30 seconds unless it is renewed, and
the reactor process renews it only while the controller is healthy. If the
process, the controller or the device connection dies, the heater switches
itself off.

**Outputs go off when a controller stops.** Switching a controller off
(its switch, **All off**, ending the experiment) puts the outputs it owned
in their safe state. A controller whose run fails stays on and keeps its
outputs (section 2.7); if its program hangs or dies, they go off by
themselves. Outputs set by hand go safe about 10 seconds after the browser page that
set them closes (section 2.9).

**Stirring and pumps.** The stirrer always starts with a short spin-up burst
and tests use 0.5. Pump runs are limited to 300 seconds per run.

**Power cut or software crash: experiments resume.** All data and the
controllers' saved state are on disk (committed about once a minute). After
a power cut the device boots, the supervisor starts, and every reactor that
was part of the experiment resumes it by itself: experiment time continues
from the newest stored data, it re-applies the outputs, and restarts the controllers that were on
(their saved state is restored; the OD calibration is kept). You lose the
data of the last minute or so before the cut (more if the file system
delays writes, section 8), and there is a gap in the data for the time the
device was down. The clock is unconfirmed after a boot unless NTP is
available (section 6). If a single process crashes, the supervisor restarts
it with a growing delay (System page: "restarting (attempt n, in x s)") and
it resumes the same way, and experiment time includes its downtime. If the supervisor itself crashes, all the programs it started stop (the
reactors lose power, as in a power cut), systemd restarts it, and it starts
everything afresh; the experiment resumes as after a power cut. If the manager
crashes, the supervisor restarts it; reactors that are running go on, but no
experiment can be created, ended or resumed until it is back. If the
datalogger crashes, the data of the last minute is lost and the supervisor
restarts it.

**Unplugging and replugging a reactor.** A reactor that disappears is shown
as `absent`; its run state is `paused` and the Dashboard shows a banner. Its
controllers are paused with their state kept, and its outputs go safe by
themselves. Plug it back in, into any slot, and the reactor resumes. Press
**Rescan slots** to find it at once, otherwise the next automatic scan does
(within a minute). A `faulted` device (for example after a bus error or
moisture on the reactor's connector) is unusable until the cause is fixed;
the next automatic scan then brings it back. To try at once, press **Reset
fault** on the System page (or `chibioctl hal reset-fault DEV`). If a reactor
jams the bus while its heater is on, the HAL switches the heater off at once
and, if that does not work, briefly power-cycles all reactors. If the bus as
a whole stops working, the HAL power-cycles all reactors until it works
again. Every start of the HAL (also after a crash) power-cycles all
reactors for a few seconds, so nothing stays switched on from before.
Experiments continue afterwards.
Details: [hal.md](hal.md), "Faults and recovery".

## 8. System setup notes

### 8.1 Reducing flash writes: ext4 commit interval and dirty page expiry

*Recommendation:* on the controller's root file system, raise the ext4
journal commit interval to about 2 minutes, and the kernel's dirty page
expiry to match:

* `/etc/fstab`: add `commit=120` to the root file system's options (the
  default is 5 s), for example `rw,noatime,commit=120,errors=remount-ro`;
  then `mount -o remount /` or reboot.
* `/etc/sysctl.d/90-chibio.conf`: `vm.dirty_expire_centisecs = 12000`
  (default 3000, that is 30 s); then `sysctl --system`.

*Why.* The experiment database (SQLite, WAL mode, `synchronous=NORMAL`) does
not `fsync` on commit, but the kernel writes dirty pages to the eMMC anyway:
ext4 commits its journal every 5 s (in `data=ordered` mode together with the
data of newly allocated blocks), and the page cache writes out pages older
than 30 s. The datalogger commits once a minute, so each commit currently
reaches the flash within seconds. With 2 minutes, consecutive commits that
change the same database pages are merged in RAM before they are written,
which reduces the write volume and the wear of the eMMC (see
[design.md](design.md), "Experiments and data").

*Cost.* Both settings apply to the whole system: a power cut or kernel crash
loses up to about 2 minutes of everything written on the device (the
experiment database, logs, system files) instead of about 5 to 30 s. A crash
of a Chi.Bio process loses nothing extra beyond what it had not yet
committed, since committed data is already in the page cache. The experiment database is not corrupted by this; at worst its
last commits are lost.

*Not applied by default.* These are system settings outside `/root/chibio`;
the Chi.Bio software does not change them. Measure before and after (for
example `/sys/block/mmcblk1/stat`, field 7: sectors written).

### 8.2 Installing, upgrading and removing; the services

The software comes as one Debian package for the device (BeagleBone Black,
Debian 10, armhf), `chibiosq_<version>_armhf.deb`, attached to each
release on GitHub (a pre-release such as `0.9.0-alpha.1` has the package
version `0.9.0~alpha.1`; the file name may show the `~` as a `.`). It needs
about 35 MB of disk (the file itself about 8 MB). Copy it to the device and, as root:

```sh
apt install ./chibiosq_0.9.0~alpha.1_armhf.deb
```

(the `./` makes apt read the file rather than look the name up).

*From the apt repository.* The packages of all releases are also in an apt
repository, `https://fgp.github.io/ChiBioSquared/debian/`, signed with its
own key. Suite `stable` has the final releases, `testing` also the alpha,
beta and rc releases. The OS image (section 8.5) is set up for `stable`; on
another installation, as root:

```sh
curl -fsSL -o /usr/share/keyrings/chibiosq-archive-keyring.gpg \
  https://fgp.github.io/ChiBioSquared/debian/chibiosq-archive-keyring.gpg
echo 'deb [arch=armhf signed-by=/usr/share/keyrings/chibiosq-archive-keyring.gpg] https://fgp.github.io/ChiBioSquared/debian stable main' \
  > /etc/apt/sources.list.d/chibiosq.list
apt update && apt install chibiosq
```

(the key's fingerprint: `D6FA 6D0C C194 AC94 16BE  39D1 0AF8 02CC D3A7 6978`).
For pre-releases, write `testing` instead of `stable`. Then `apt upgrade`
also upgrades the Chi.Bio software, so run it only between experiments
(see *Upgrading* below).

What goes where:

| Path | Contents |
|---|---|
| `/usr/bin/chibioctl` | the command-line tool (section 3) |
| `/usr/lib/chibiosq/` | the programs the services run: `chibio-supervisor` and the programs it starts (`chibio-hal`, `chibio-datalogger`, `chibio-reactor`, `chibio-manager`), and `chibio-web` |
| `/usr/lib/chibiosq/scripts/std/` | the shipped control scripts (section 4.1) |
| `/lib/systemd/system/chibiosq.service`, `chibiosq-web.service` | the services |
| `/etc/default/chibiosq` | the configuration (section 8.4), all settings commented out |
| `/var/lib/chibiosq/` | the data directory (section 5.1), created on installation |
| `/run/chibio/` | the sockets, while the control stack runs |
| `/usr/share/doc/chibiosq/examples/journald-chibio.conf` | the optional journal settings of section 8.3 |

The control stack and the web service are the systemd units
`chibiosq.service` and `chibiosq-web.service`. Installation enables and
starts both. Stopping the
control unit stops its children in order (the manager, then the reactors
write a final checkpoint, the datalogger writes what still arrives, then
the HAL switches everything off); allow up to two minutes. Their settings
(web port, data directory, system script directory, commit interval,
real-time priorities) are in section 8.4.

*Upgrading.* Upgrade only between experiments (no experiment current, or
at least none you mind interrupting): `apt install ./chibiosq_<new>_armhf.deb`
(or, from the apt repository, `apt update && apt upgrade`) stops both services, replaces the programs and starts the services again.
An experiment in progress does not survive a version change, and while the
software is young, a new version may not read the experiments of an older
one: export what you need first (section 5.2). Your changes to
`/etc/default/chibiosq` are kept (dpkg asks if the shipped file changed
too).

*Removing.* `apt remove chibiosq` stops the services and removes the
programs; the configuration and the data stay. `apt purge chibiosq` also
removes `/etc/default/chibiosq`. Neither deletes the data directory
`/var/lib/chibiosq` (your experiments and your own scripts): delete it by
hand if you no longer need it.

*Unit files in `/etc/systemd/system/`.* A `chibiosq.service` or
`chibiosq-web.service` there (from an installation by hand) takes
precedence over the package's; the package warns about it on installation.
Remove it (`rm /etc/systemd/system/chibiosq.service
/etc/systemd/system/chibiosq-web.service && systemctl daemon-reload`)
unless you want it. (`chibiosq-dev.service` and `chibiosq-web-dev.service`
there are the units of a development set-up, from `deploy/`: they run the
stack from `/root/chibio` with test data and conflict with the package's.) For a local change to a unit, use
`systemctl edit chibiosq` (a drop-in file), not the file in
`/lib/systemd/system/`, which an upgrade replaces.

### 8.3 Logs: a capped journal instead of rsyslog

The services log to journald (the web interface shows it under System → Log, section 2.13): `journalctl -u chibiosq` (the whole
control stack: supervisor, HAL, datalogger, reactors and manager),
`journalctl -u chibiosq-web`.
Every line carries fields to filter by: a reactor's lines carry its
device (`journalctl -u chibiosq DEVICE=<id>`), a script's lines its name
(`journalctl -u chibiosq SCRIPT=thermostat`). The scripts' warnings and
errors (`log_warn`, `log_error`) and their failed runs are only here, not
in the experiment's data: `journalctl -u chibiosq TARGET=script -p
warning` shows the scripts' warnings and errors, `journalctl -u chibiosq
TARGET=script_failure` the failed runs (a failed run also shows on the
script's status and as an alert in the web UI).
Each unit has a log rate limit (`LogRateLimitIntervalSec`,
`LogRateLimitBurst` in the unit file): beyond 1000 lines a minute journald
drops lines and logs how many it dropped. This needs no setup.

*Optional.* The Chi.Bio software works with the logging setup the system
comes with; nothing below is required. On a stock Debian image, though,
rsyslog copies every log line to text files in `/var/log` on the flash,
rotated by date only, with no size cap: a fault that logs in a loop could
fill the flash within hours. If nothing on the controller needs those text
files (no tool reads them; the logs are read with `journalctl`), we
recommend replacing rsyslog with a capped journal.

*Recommendation:* keep the journal on the flash with a fixed size cap of
32 MB, and remove rsyslog. journald deletes the oldest logs to stay within
the cap, so the logs cannot fill the flash. It keeps them in files of at
most 1 MB, a new one at least daily, so it deletes them in small steps;
the cap holds weeks of normal
operation, and the logs survive a reboot or power cut. Programs that log
through syslog (`/dev/log`) still do: their lines go into the journal
(`journalctl -t sshd`, `journalctl -k` for the kernel). Setup (once, as
root; outside `/root/chibio`):
1. Copy `/usr/share/doc/chibiosq/examples/journald-chibio.conf` (in the
   source: `deploy/journald-chibio.conf`) to
   `/etc/systemd/journald.conf.d/chibio.conf`.
2. `mkdir -p /var/log/journal && systemd-tmpfiles --create --prefix /var/log/journal`
3. `systemctl restart systemd-journald`
4. `systemctl disable --now rsyslog`, then `apt-get purge rsyslog`, and
   delete its old files in `/var/log` (`syslog*`, `daemon.log*`,
   `messages*`, `kern.log*`, `auth.log*`, `debug*`).

The size cap is a setting of journald as a whole and cannot be set in a
unit file; that is why it is a separate file.

*Not applied by default.* These are system settings outside `/root/chibio`;
the Chi.Bio software does not change them.

### 8.4 Configuration: port, data and script directories

The units read the file `/etc/default/chibiosq` (installed by the package
with every setting commented out; in the source `deploy/chibiosq.default`).
Without the file, or for a setting it leaves out, the defaults below apply:
`CHIBIO_DATA_DIR` and `CHIBIO_SYSTEM_SCRIPT_DIR` are set in
`chibiosq.service` and `CHIBIO_LISTEN` in `chibiosq-web.service`; the other
three are the programs' own defaults.

| Setting | Default | Read by |
|---|---|---|
| `CHIBIO_LISTEN` | `0.0.0.0:5000` | the web service: address and port of the web interface |
| `CHIBIO_DATA_DIR` | `/var/lib/chibiosq` | the control stack: `state/`, `experiments/` and the user script directory `scripts/` (section 5.1) |
| `CHIBIO_SYSTEM_SCRIPT_DIR` | `/usr/lib/chibiosq/scripts` | the control stack: the shipped scripts (section 4.1) |
| `CHIBIO_COMMIT_INTERVAL` | `60` | the datalogger: seconds between commits of the experiment database (what arrived since the last commit is lost in a power cut or a crash of the datalogger) |
| `CHIBIO_REACTOR_MEMORY_MAX` | `32` | the supervisor: memory limit of each reactor process in MiB (`0`: none). Over it the kernel kills the process and the supervisor restarts it — a runaway script. Needs `Delegate=memory` in `chibiosq.service` |
| `CHIBIO_RT` | `on` | the supervisor, the HAL and the reactors: real-time priorities; `off` runs them at normal priority, for diagnosis only |

For example, to serve the web interface on port 80:

```sh
echo 'CHIBIO_LISTEN=0.0.0.0:80' >> /etc/default/chibiosq
systemctl restart chibiosq-web
```

The file has one `NAME=value` per line, without spaces around `=`; lines
starting with `#` are comments. A changed setting takes effect when the unit
that reads it restarts: `chibiosq-web` for the port (possible during an
experiment), `chibiosq` for the directories. Change the data
directory only when no experiment is current: the control stack looks for
the current experiment there and does not find the old one. `chibioctl`
does not read this file; its commands that read the data directory directly
(`--data-dir`) take `CHIBIO_DATA_DIR` from the environment
(`export CHIBIO_DATA_DIR=...`).

### 8.5 Installing from the OS image

The latest final release (the highest version that is not an alpha, beta or
rc pre-release) also has a
complete system image for the controller (older releases keep only their
package),
`chibiosq-os-<version>.img.xz` (about 150 MB; a SHA-256 checksum file next to
it). It is the Chi.Bio OS image of 2021 (BeagleBoard.org Debian 10 IoT,
kernel 4.19.94-ti-r61) with these changes:

* the Chi.Bio software installed (the package of section 8.2), starting at
  boot, with the web interface on port 80 (`http://chibio.local/`);
* no legacy software: neither its files nor a service for it;
* none of the base image's other web servers and development tools: no
  nginx, Cloud9 IDE, Node-RED, BoneScript or Node.js, no Python, no
  compilers. What remains: the boot loader, the kernel and its device
  tree overlays, the eMMC flasher and BeagleBoard's start-up scripts,
  networking (connman, dnsmasq, Avahi), SSH, the journal, apt and gnupg,
  `sudo`, and some tools (`i2c-tools`, `curl`, `wget`, `less`, `nano`,
  `vim`, `sshfs`, `screen`, `tmux`, `htop`, `moreutils`). `git` is gone
  too;
* no Wi-Fi or Bluetooth (neither firmware nor tools): the controller is
  connected by Ethernet or USB (section 8.6);
* Debian 10 updated to its last release (2024, from archive.debian.org),
  except the kernel (below);
* no rsyslog: the logs are in the journal (`journalctl`), kept on the flash
  with a size cap as in section 8.3 (`/etc/systemd/journald.conf.d/chibio.conf`:
  at most 32 MB in files of 1 MB, at least 200 MB left free);
* host name `chibio` (section 8.6).

*The image erases the controller.* It is an eMMC flasher: booted from an
SD card, it copies itself to the BeagleBone's built-in flash (eMMC),
replacing whatever system and data are there, then switches the board off.
Copy your experiments off first (section 5.3).

1. Write the image to a microSD card (4 GB or more), for example with
   balenaEtcher (it reads the `.xz` directly) or
   `xzcat chibiosq-os-<version>.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync`
   (`/dev/sdX`: the card; check twice).
2. Switch the controller off, insert the card, hold the boot button (S2,
   next to the SD slot) and switch it on; release the button when the
   LEDs start to flash.
3. Flashing takes about 10 minutes; the four user LEDs light in a running
   pattern. When it is done the board switches itself off (all LEDs off).
4. Remove the card and switch the controller on. It boots from the eMMC.

*First boot.* The first start takes a minute or two longer: the board
creates new SSH host keys and a machine ID (the image contains neither, so
each controller has its own). SSH clients that knew the controller before
warn about the changed host key; remove the old entry
(`ssh-keygen -R chibio.local`). The clock is right once the controller has
reached an NTP server (section 6).

*Logging in.* The image keeps the passwords of the 2021 Chi.Bio OS image:
user `debian`, password `temppwd` (it may use `sudo`), and `root` with the
password `root`; SSH accepts both. Change them at the first login (`passwd`;
`sudo passwd root`), or better, put your SSH key into `~/.ssh/authorized_keys`
and switch password logins off. Keep the controller on a trusted network
in any case (section 2.1).

*The kernel is held.* The controller needs its kernel, 4.19.94-ti-r61 as
in the 2021 Chi.Bio OS image: a Chi.Bio rebuild of BeagleBoard's kernel
(<https://github.com/beagleboard/linux/tree/4.19.94-ti-r61>) whose I2C
driver gives up a failed transfer after about 50 ms instead of about 2 s.
No package provides this build, and BeagleBoard's package of the same name
would replace it with the stock one. The image therefore
holds the kernel, boot and firmware packages (`apt-mark showhold` lists
them), forbids installing any kernel package
(`/etc/apt/preferences.d/chibiosq-kernel`), and has BeagleBoard's package
repository (repos.rcn-ee.com, which offers newer kernels) switched off in
`/etc/apt/sources.list`. `apt update && apt upgrade` is safe: it upgrades
Debian 10 packages only. Don't remove the holds, don't switch the
BeagleBoard repository on, and don't run BeagleBoard's
`/opt/scripts/tools/update_kernel.sh`.

*Sources.* The image contains free software under several licenses (the
kernel and U-Boot under GPL-2.0, Debian's packages, the Chi.Bio software
under GPL-3.0). `/usr/share/doc/chibiosq-os/SOURCES` on the controller says
where the source of each part is; the license of each package is in
`/usr/share/doc/<package>/copyright`.

### 8.6 Networking

The controller has two network connections; the image sets them up as
follows (BeagleBoard's defaults):

* *Ethernet (RJ45, `eth0`)*: a DHCP client. The network's DHCP server
  assigns the address (a fixed address for the controller is set up
  there, by its MAC address). eth0 is managed by connman, and only by
  it (`/etc/network/interfaces` configures only the loopback interface). A
  fixed address instead of DHCP:
  `connmanctl services` (shows the service name, `ethernet_<mac>_cable`),
  then `connmanctl config ethernet_<mac>_cable --ipv4 manual <address>
  <netmask> <gateway> --nameservers <dns>`; back to DHCP with
  `--ipv4 dhcp`.
* *USB (the mini-USB port, to a PC)*: the board appears as a network
  adapter and gives the PC an address by DHCP. The controller is
  `192.168.7.2` (the PC gets 192.168.7.1; the RNDIS adapter, for Windows)
  and `192.168.6.2` (the PC gets 192.168.6.1; the second adapter, for Linux
  and macOS). BeagleBoard's start-up script sets it up, dnsmasq serves the
  addresses; the settings are in `/etc/default/bb-boot`. connman leaves the
  USB interfaces alone.

*Finding the controller.* It announces itself by mDNS (Avahi) on all
interfaces: `http://chibio.local/` opens the web interface, `ssh
debian@chibio.local` logs in, and the web interface shows up as "Chi.Bio
(chibio)" in DNS-SD/Bonjour browsers. With several controllers on one
network, rename them (`sudo hostnamectl set-hostname chibio-2`, and the
same name in `/etc/hosts`, then reboot); otherwise Avahi renames the second
one to `chibio-2.local` by itself, and which one gets which name depends on
the order they start in. Over USB, `http://192.168.7.2/` always works.

## 9. Troubleshooting

| Symptom | Cause and remedy |
|---|---|
| Page does not load | The web service is down or the address is wrong: `systemctl status chibiosq-web`; the port is 5000 unless `/etc/default/chibiosq` sets another (section 8.4). |
| "Manager unreachable" | The control stack is down or restarting, or the manager alone is: `systemctl status chibiosq`; wait a minute. Reactors that are running go on meanwhile; experiments resume by themselves. |
| "Datalogger unreachable" | The datalogger is down or restarting: no new data is stored and the live values are missing until it is back (at most a minute of data is lost). Wait a minute, then `systemctl status chibiosq`. |
| The controller rebooted by itself | The stack got no CPU (for example an interrupt storm on the I2C bus after a reactor's power was unplugged), and the starvation watchdog rebooted it: look for "starvation watchdog" in `journalctl -b -1 -k` and `journalctl -b -1 -u chibiosq`. The experiment resumes by itself after the boot. Stop the stack (`systemctl stop chibiosq`) before unplugging a reactor's power. |
| "HAL down" / "HAL unhealthy" | See the HAL card on the System page (bus state, watchdog). A HAL that does not come back needs `systemctl restart chibiosq`. |
| "No reactors found" | Plug a reactor in and press **Rescan slots** (System page, up to 35 s). Check the slot table: "unidentified" means the board's ID cannot be read. |
| Reactor `faulted` | Fix the cause (moisture, connector). It comes back by itself within a minute (after repeated jams up to five); **Reset fault** tries at once. |
| Reactor `absent` / `paused` | It is unplugged or lost power. Reconnect; it resumes by itself. |
| "Not in the experiment" | The reactor has not been added: Setup tab. |
| Cannot add a reactor / validation error | Read the red messages on the Setup tab: a script that does not load, or a missing dependency (for example OD needs the chemostat). |
| No OD, or the turbidostat does not pump | See the *OD status* of the OD controller: it is off, not calibrated, or still calibrating (section 2.6). |
| OD status "measurement failed" | The OD cannot be measured: check the reactor's connection. Nothing is pumped meanwhile; it tries again every minute. |
| OD status "waiting for the temperature" | The thermostat is off, or the temperature has not settled. Switch the thermostat on. |
| A controller shows "the last run failed" | Read the message in the banner (and the alerts). The controller keeps running and tries again at its next event; fix the cause, or switch it off. |
| Manual control greyed out | The output belongs to a controller: switch it off on the Controllers tab. Or the live connection is down. |
| "Clock unconfirmed" | Confirm the time (section 6). |
| Cannot create an experiment | Another experiment is current (end it), or the clock is unconfirmed (use "Confirm time and create"). |
| A setting is not in the web interface | Use `chibioctl reactor DEV set NAME VALUE` (for example `hw.led_v.scale`). |
| Heater not heating, "heater locked" | Section 7: clear it on the System page after finding the cause. |
| A chart stays empty | No samples recorded in the range yet; or a history request failed and is not retried: reload the page. |

Known limitations (the full list is in [openissues.md](openissues.md)):

* The Dashboard shows the default (OD 0.000) before the first OD value.
* The external temperature says nothing about the room or a reactor: it
  comes from one sensor on the control board, which all reactors share, and
  reads about 40 C.
* The IR sensor of some reactors is noisy (about 1 C jumps); the thermostat
  is built to cope with that.
* The web interface cannot set `hw.led_v.scale`.
