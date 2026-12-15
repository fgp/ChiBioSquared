# ChiBioSquared — development guide

How to build, test and deploy the Rust stack described in
[design.md](design.md). The HAL is described in [hal.md](hal.md), control
scripts in [controlscripts.md](controlscripts.md), and the commands and
web UI from a user's point of view in [usermanual.md](usermanual.md). Device
rules (heater safety, actuator envelope, permissions, hardware lock) are in
the `deploy-and-run-on-device` skill
([.claude/skills/deploy-and-run-on-device/SKILL.md](../.claude/skills/deploy-and-run-on-device/SKILL.md),
summarised in [`CLAUDE.md`](../CLAUDE.md)) and take precedence over
anything here.

## Layout

```
Cargo.toml              workspace; ALL third-party versions live in [workspace.dependencies]
Cargo.lock              committed
.cargo/config.toml      aliases `cargo xbuild` / `cargo xtest`, armv7 musl target settings
crates/
  chibio-api/           contracts: shared types, HAL and backend traits, SafetyConfig,
                        ReactorControl / ControlService, data formats      (lib)
  chibio-clock/         Clock trait, SystemClock, VirtualClock             (lib)
  chibio-rpc/           tarpc services, socket paths, deadlines, clients   (lib)
  chibio-hal-core/      backend-independent HAL logic: leases, interlock,
                        envelope, fault model, watchdog policy             (lib)
  chibio-hal/           real backend and drivers; bins `chibio-hal`,
                        `chibio-hal-client`, `chibio-hal-diag`             (lib + bins)
  chibio-sim/           simulator backend with fault injection             (lib)
  chibio-store-read/    read-only access to experiment databases (records,
                        samples, history, checkpoints); used by
                        chibio-control                                     (lib)
  chibio-control/       the reactor process: variable store, adapters,
                        Rhai runtime, storage; bin `chibio-reactor`        (lib + bin)
  chibio-supervisor/    bin `chibio-supervisor`: the main process          (bin)
  chibio-web/           bin `chibio-web`: web service, serves `web/`       (lib + bin)
  chibioctl/            bin `chibioctl`: command line, `script test`       (bin)
  chibio-testkit/       tests only: scenarios, fault injection, invariant
                        checks, device fault campaign                      (lib + bins)
scripts/std/            the standard Rhai scripts (thermostat, chemostat, od,
                        turbidostat, zigzag, fluorescence,
                        legacy_control)
web/                    browser app (index.html, app/, vendor/), embedded
                        into chibio-web at build time
deploy/                 build.sh, deploy.sh, device-test.sh, fault-campaign.sh, env.sh;
                        systemd units chibiosq.service, chibiosq-web.service
scripts/ci/             smoke test on the simulator, run by CI (.github/workflows/ci.yml)
tools/validation/       scripts for on-device measurements
tests/fixtures/         legacy golden I2C traces and characterisation vectors
docs/                   design, hal, controlscripts, usermanual, openissues,
                        todos, looseends, legacy-architecture, FAULT-TEST-PLAN,
                        debugging/, measurements/, research/
```

## Toolchain

* Rust via rustup (stable; the workspace declares `rust-version = 1.85`, so
  the lock file resolves to crates that build with 1.85). Edition 2024.
* Cross-compiling: `rustup target add armv7-unknown-linux-musleabihf`,
  `cargo install cargo-zigbuild`, and zig (installed as a snap).
* `~/.cargo/bin` may not be on `PATH`; the deploy scripts add it.
* **zig's snap lib directory is read-only.** cargo-zigbuild needs
  `ZIG_LIB_DIR` pointing to a writable copy. The scripts use (and create if
  missing) the shared copy `~/.cache/chibio/zig-lib`
  (`cp -r /snap/zig/current/lib ~/.cache/chibio/zig-lib`).

## Building and testing on the host

```sh
cargo build
cargo test
cargo clippy --all-targets      # must be warning-free
cargo doc --no-deps             # the contracts are documented in rustdoc
```

### Memory and disk on the dev PC (agents)
The dev PC has 7 GB of RAM, 4 GB of swap and a RAM-backed `/tmp`. On
2026-12-15, parallel builds of several agents pushed memory pressure so high
that `systemd-oomd` killed the whole Claude app: every session's commands run
inside the app's cgroup, and oomd kills the biggest cgroup as a whole.
Agents therefore:
- **Run every build and test in its own memory-capped scope,** so that a
  runaway build fails alone instead of taking the app down:
  ```sh
  systemd-run --user --scope --quiet -p MemoryMax=3G -p MemorySwapMax=1G \
    nice cargo test --release -p chibio-testkit
  ```
  (No system configuration is needed: the unit is temporary and disappears
  when the command ends. Exit code 137 means the cap was hit.)
- **Build one thing at a time,** with `CARGO_BUILD_JOBS=2` (or 1 for large
  test links), across all sessions and subagents.
- **Share build directories and clean up.** A worktree's `target/` grows to
  12–55 GB. Subagents working on one effort share one `CARGO_TARGET_DIR`;
  `cargo clean` a worktree as soon as its work is merged or abandoned.
- **Keep `/tmp` small:** it is RAM. Delete scratch copies of databases and
  logs as soon as they are no longer needed; keep data worth keeping in the
  worktree instead.

Dependencies: add a new third-party crate only to `[workspace.dependencies]`
in the root `Cargo.toml` (in a separate small commit, mentioned in your
report), and refer to it from your crate with `foo = { workspace = true }`.
Every crate has `[lints] workspace = true`.

## Building for the device

```sh
deploy/build.sh                 # all binaries, release, armv7 static musl
deploy/build.sh -p chibioctl    # one package
```
Output: `target/armv7-unknown-linux-musleabihf/release/<bin>`. Release
profile: `opt-level = "s"`, thin LTO, `panic = "unwind"` (native script
functions' panics must be catchable).

## Deploying

```sh
deploy/deploy.sh                       # build, then copy to chibio:/root/chibio/dev/<branch>/bin/
deploy/deploy.sh --no-build
deploy/deploy.sh --dest /root/chibio/bin   # the location the systemd units use
```
Environment overrides: `CHIBIO_HOST` (default `chibio`), `CHIBIO_DEVICE_DIR`
(default `/root/chibio/dev/<current branch>`). The script refuses
destinations outside `/root/chibio`.

## Running tests on the device

```sh
deploy/device-test.sh -p chibio-api                 # cross-build test binaries, copy, run
deploy/device-test.sh -p chibio-hal -- fake_bus     # pass a filter to the test binaries
deploy/device-test.sh -p chibio-hal --test hw_driver_reload -- --ignored   # a hardware test
```
Test binaries go to `/root/chibio/dev/<branch>/tests/` without debug symbols,
one at a time, and are deleted after their run: **the device has very little
disk space**. Pure tests
(FakeBus, serde, logic) need no lock. **Anything that touches I2C or GPIO
must hold the hardware lock** (`flock /tmp/chibio-hw.lock …`), needs the
legacy service stopped (`systemctl stop chibio-legacy`), and — because the reactors
are only powered while the watchdog GPIO toggles — must run with the HAL's
watchdog (or an equivalent toggler) active. Hardware tests should be
`#[ignore]`d by default so a plain `cargo test` never touches the bus.

**After an upgrade of the device's OS** run `hw_driver_reload` (as above, with
the HAL stopped). Its two tests check that the HAL can still reload the
kernel's I2C driver (docs/hal.md 7.6) while another program has the bus open:
* `hw_driver_reload` reloads the working driver;
* `hw_crashed_driver_reload` **first crashes the driver**: it lets the
  controller go to sleep and keeps the driver's interrupt thread from running
  until then. If the reload fails, the device needs a reboot. To leave this
  test out, add `--exact hw_driver_reload`. It also fails if the driver does
  not crash any more; then it has served its purpose.

Heating tests: see the `deploy-and-run-on-device` skill.

### The device fault campaign (docs/FAULT-TEST-PLAN.md §6.3)

```sh
deploy/fault-campaign.sh --set device-sim                    # lock-ups on the simulator, on the device
deploy/fault-campaign.sh --set device-sim --only sim-experiment    # only the experiment on 8 simulated reactors, with faults
deploy/fault-campaign.sh --set device-h0 --slots M0,M3,M4 [--only a,b,...]    # heater off: strace I2C faults, signals
deploy/fault-campaign.sh --set device-h0 --slots M0,M3,M4 --dry-run           # print what would run
chibio-fault-campaign --list --set device-h0                 # the scenarios
```
The script builds, deploys to `/root/chibio/dev/<branch>/`, stops the legacy
service if it runs, checks that the device is free (no other stack, lock
free) and that `strace` is there (hardware sets), runs `chibio-fault-campaign --execute` and fetches the
report (`fault-report.md`, `campaign.stderr`, per-scenario process logs in
`logs/<scenario>/`). The runner starts a fresh stack for every scenario
(`StackDeviceRig` over `StackRig`; sockets in `/tmp/cbtk*`, data under the
report directory) and stops it with SIGTERM at the end of the scenario, so
nothing else may use the bus meanwhile. The sets `device-h2` and `device-h1`
heat (H2: duty 0.3 with a TTL of 1 s through a direct HAL lease; H1: the std
thermostat with its target limited to 30 °C): the heater rules of the skill
and of docs/FAULT-TEST-PLAN.md §5 apply.

## Running the HAL server (`chibio-hal`)

```sh
# Anywhere (simulator on the system clock; no hardware, no lock):
cargo run -p chibio-hal -- --backend sim --socket-dir /tmp/chibio
cargo run -p chibio-hal --bin chibio-hal-client -- devices

# On the device (legacy service stopped; holds /tmp/chibio-hw.lock for its lifetime):
systemctl stop chibio-legacy
/root/chibio/dev/<branch>/bin/chibio-hal --backend real --socket-dir /tmp/chibio
```
Options: `--backend real|sim` (default `real`), `--config <hal.toml>` (a
`HalConfig`: `[safety]`, `[watchdog]`, …; an unreadable, unknown-key or invalid file makes the HAL
refuse to start), `--socket-dir` (else `$CHIBIO_SOCKET_DIR`, else
`/tmp/chibio`), `--log-level` / `RUST_LOG`. Sim only: `--sim-reactors
M0,M2` (optionally `M0=<device-id>`), `--sim-seed`, `--sim-initial-temp`,
`--sim-initial-od` (default 0), `--sim-nominal-latency`,
`--sim-watchdog-powers-reactors`. Logs go to stderr
(journald); the active safety limits are logged at start. The socket
`<dir>/hal.sock` appears only once the HAL is ready (watchdog running, boot
wait done, initial scan done).

* **Start-up (real):** refuses if `app.py`/gunicorn runs, if the hardware
  lock is held, or if a HAL already serves the socket. Exit code 1 for every
  start-up failure.
* **Shutdown:** SIGTERM/SIGINT → stop serving, all-off on every reactor, stop
  the watchdog (reactors lose power: the documented safe state), watchdog pin
  low, remove the socket, release the lock, exit 0. A second signal exits at
  once. A panic in a `hal-*` thread aborts the process (watchdog stops).
* **Sim:** the watchdog `boot_wait` is cut to 0.1 s unless
  `--sim-watchdog-powers-reactors` is given or the config sets it.

`chibio-hal-client` (a test client; the real CLI is `chibioctl`, see
[hal.md](hal.md), "Tools"):
`devices | health | scan | info M0 | temps M0 | spectrum M0 --light
LASER650=0.5 | set M0 LEDA=0.1 --hold 2 | set M0 HEAT=0.3 --ttl 1 --hold 3 |
pump M0 P1 forward 1.5 | all-off M0 | all-off-everywhere | reprobe M2 |
reset-fault M0 | stress --secs 300 M0 M2`.
A device is a slot name or a device ID. The client itself enforces the
CLAUDE.md test limits (heater ≤ 0.3 duty and
≤ 1 s TTL with an IR cut-off; stirrer, LEDs, laser ≤ 0.5; pumps ≤ 2 s; no UV).
`chibio-hal-diag` (`probe`, `outputs`, `stress`, `jam`, `core`,
`emergency-off`) exercises the real backend directly, under the lock and
with its own watchdog; see [hal.md](hal.md), "Tools".

Tests: `cargo test -p chibio-hal --test server_sim` starts the binary and the
in-process server on the simulator.

## Running the full stack (`chibio-supervisor`, `chibioctl`)

The supervisor is the main process ([design.md](design.md),
"Supervisor"): it spawns
`chibio-hal` and one `chibio-reactor --device <id>` per present device, from
`--bin-dir` (default: its own directory), and serves `ControlService` on
`<socket-dir>/control.sock`.

```sh
# Anywhere (simulator; no hardware, no lock). Sockets must be short paths.
cargo build --bins
target/debug/chibio-supervisor --backend sim --sim-reactors M0,M2 \
    --socket-dir /tmp/chibio --data-dir /tmp/chibio-data --script-dir scripts
# On the device (legacy service stopped; the HAL it spawns takes the lock):
D=/root/chibio/dev/<branch>
$D/bin/chibio-supervisor --backend real --socket-dir /tmp/chibio \
    --data-dir $D/data --script-dir $D/scripts
```
Options: `--backend real|sim`, `--hal-config <hal.toml>`, `--socket-dir`, `--data-dir` (env `CHIBIO_DATA_DIR`),
`--bin-dir`, `--script-dir` (the user's script library, passed to the
reactors; default `<data-dir>/scripts`), `--system-script-dir` (env
`CHIBIO_SYSTEM_SCRIPT_DIR`; the shipped scripts, searched first, passed to
the reactors; default none), `--ntp-flag` (default
`/run/systemd/timesync/synchronized`), `--no-timedatectl`,
`--no-set-system-clock` (tests without `CAP_SYS_TIME`), `--rescan-interval`
(60 s), `--wal-checkpoint-interval` (900 s), `--ping-interval` (5 s),
`--max-poll-failures` (6), `--hal-ready-timeout` (120 s),
`--reactor-ready-timeout` (600 s), `--max-backoff` (60 s), and the sim options of
`chibio-hal` (`--sim-reactors`, `--sim-seed`, `--sim-initial-temp`,
`--sim-initial-od`, `--sim-nominal-latency`, `--sim-watchdog-powers-reactors`).

On a machine where systemd does not report the clock as NTP-synchronised
(macOS, containers) the clock stays `Unconfirmed` and `experiment create` is
refused. Pass `--ntp-flag <an existing file>` to treat the clock as
synchronised (as `scripts/ci/sim-smoke.sh` does). `time confirm` and
`experiment create --confirm-time` set the system clock, which needs root
unless the supervisor runs with `--no-set-system-clock`; the reactors see a
confirmation only at their next poll (2 s), so a `join` right after it can
still be refused.

**Simulated vials start blank** (OD 0, medium only; logistic growth from 0
stays 0), as a real vial does when the zero is calibrated. The workflow on
the simulator is the one of the device: run `thermostat`, `chemostat` and
`od`, trigger `od.calibrate` (it takes at least 20 min after the thermostat
reports `thermalized`), then **inoculate**, then activate the turbidostat:

```sh
export CHIBIO_SOCKET_DIR=/tmp/chibio   # chibioctl's default is /run/chibio
chibioctl sim inoculate M0 0.1     # true OD of the simulated vial (0 to 10)
```
This calls `HalAdmin::sim_set_od` on the HAL, which only the simulator
backend implements (the real backend, and so a real HAL, answers
`InvalidArgument`: it is not possible against hardware). From Rust:
`HalClient::sim_set_od(&device_id, od)`, in-process tests
`SimBackend::set_od(slot, od)`. For a growing culture from the start (tests,
demos) use `--sim-initial-od 0.05` (`ReactorConfig::initial_od`).

* **Children** run in their own process group (Ctrl-C reaches only the
  supervisor, which stops them in order) with inherited stdout/stderr.
  Exited children are respawned with back-off (1, 2, 4 … 60 s; reset after
  60 s of uptime); a reactor's leases are force-released first. A child that
  fails `max-poll-failures` polls in a row is killed and respawned. A HAL
  restart leaves the reactor processes running (they pause and re-apply their
  outputs).
* **Adoption:** if the supervisor dies, its children keep running. A new
  supervisor finds them by their sockets (`SO_PEERCRED` for the HAL, `ping`
  for reactors) and adopts them instead of spawning new ones; it watches
  adopted processes through `/proc/<pid>/stat`. The systemd unit
  (`deploy/chibiosq.service`) therefore uses `KillMode=process` (the supervisor stops its children
  itself on SIGTERM).
* **SIGTERM/SIGINT:** reactors get SIGTERM (final checkpoint, runs resume
  later; 45 s, then SIGKILL), then the HAL (all-off, watchdog stop; 30 s),
  then the control socket is removed; exit 0.
* **Experiments:** `create_experiment` needs a trusted clock (or
  `confirm_time` in the request) and tells every reactor (`join_experiment`);
  `end_experiment` calls `leave_experiment` on every reactor, marks the
  experiment ended in its database, truncates the WAL and removes the
  pointer. Every `--wal-checkpoint-interval` (900 s) the supervisor runs
  the durability tick (`wal_checkpoint(PASSIVE)`) on the current
  experiment's database ([design.md](design.md), "Writes and durability").
  A reactor process whose experiment differs from the current one is told
  to join/leave by the supervisor's poll (reconciliation).
* **Clock trust** (`time_status`, polled by the reactors every 2 s):
  `Synced` from the NTP flag file or `timedatectl show -p NTPSynchronized`,
  unless the wall clock is before the newest checkpoint; `confirm_time` sets
  the system clock (`clock_settime`) only while `Unconfirmed` and is kept in
  `state/time_confirmation.json` for the rest of the boot (kernel boot ID).
  Once trusted, the state stays trusted; wall-clock steps are logged, and an
  NTP correction after a user confirmation is logged as `clock_discrepancy`.

`chibioctl` (any machine with access to the socket directory; `--socket-dir`,
default `/run/chibio`; `--json`):

```
chibioctl status | reactors | health | rescan
chibioctl time status | time confirm <epoch-ms|YYYY-MM-DDTHH:MM:SSZ>
chibioctl experiment create <name> [--confirm-time T] | current | list | end
chibioctl experiment notes [TEXT | --file F | --clear] [--experiment F] | history ...
chibioctl experiment name <dev> <name> | name <dev> --clear
chibioctl reactor <dev> status | vars [--all] [--prefix P] | set <var> <value> [--hold] [--session ID] | release <session> <res>
chibioctl reactor <dev> join [--std] [--script NAME=lib:std/x.rhai|NAME=file.rhai]... [--config run.json]
chibioctl reactor <dev> activate <script> | deactivate <script> | all-off
chibioctl reactor <dev> records [--after N] [--limit N] [--tail] [--follow] [--newest] [--before SEQ] [--kind K]... [--event E]... [--source S]... | history | updates
chibioctl reactor <dev> script-state <script> | measure temps|od [N] | restart
chibioctl checkpoint <dev> [--experiment F] [--data-dir ROOT]
chibioctl export [--experiment F] [--device D]... [--data-dir ROOT (offline)]
chibioctl hal devices | health | scan | info <dev> | temps <dev> | reprobe <slot> | all-off <dev>
chibioctl hal reset-fault <dev> | reset-heater-lock <dev>
chibioctl sim inoculate <dev> <od> | sim snapshot <dev>                  # simulator HAL only
chibioctl fault inject <bus|M0|device:ID> <kind...> [--start-after D] [--duration D] [--burst ON/OFF] [--probability P] [--count N]
chibioctl fault inject --json-spec '<FaultSpec JSON>' | fault clear [id] | fault list   # simulator HAL only
chibioctl script test <file.rhai> --sim 30m [--with-std] [--lib std/fluorescence.rhai] [--init VAR=VALUE] [--temp 25]
```
`experiment` can be abbreviated `exp`. The complete command reference is in
[usermanual.md](usermanual.md), "chibioctl".
`<dev>` is a slot (`M0`), a device ID or a readable name. `script test` runs the whole reactor
runtime on an in-process simulator and virtual clock (hours in seconds) and
exits 1 if a run failed. See [controlscripts.md](controlscripts.md),
"Testing a script".

A complete example run (standard scripts, calibration, export) is in
[usermanual.md](usermanual.md), "A complete example".

Tests: `cargo test -p chibio-supervisor --test full_stack` runs the real
binaries on the simulator (kill -9 of a reactor, the HAL and the supervisor;
clean restart; end and CSV export; clock trust and pointer repair).

## Running the web service (`chibio-web`)

The supervisor does not start it. With a stack running (see above):

```sh
target/debug/chibio-web --socket-dir /tmp/chibio     # then open http://localhost:5000
target/debug/chibio-web --socket-dir /tmp/chibio --web-root web   # serve web/ from disk: edit and reload
```
Options: `--listen` (else `$CHIBIO_LISTEN`, else `0.0.0.0:5000`),
`--socket-dir` (else `$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`), `--web-root`
(serve the frontend from this directory instead of the copy embedded at
build time); log filter in `RUST_LOG`.

## Inspecting experiment data

Each experiment is one SQLite database,
`<data-dir>/experiments/<folder>/experiment.sqlite` (layout and tables:
[design.md](design.md), "Experiments and data"; the schema is in
`crates/chibio-control/src/storage/db/schema.rs`). It can
be read while the experiment runs, with any SQLite tool of **version 3.37
or newer** (the tables are `STRICT`; older versions refuse the schema as
malformed; Debian 10's Python has 3.27). Two rules:
* **Open it read-only** (`sqlite3 -readonly`, `?mode=ro` in a URI, or
  `sqlite3.connect("file:…?mode=ro", uri=True)` in Python). Only the
  supervisor and the reactor processes write; a manual write can break the
  invariants the reactors rely on (contiguous `seq`, one run configuration).
* **Keep transactions short** and close the connection when done. An open
  read transaction (an unfinished query, a notebook holding a cursor, a
  `BEGIN` without `COMMIT`) keeps the WAL from being reset, so
  `experiment.sqlite-wal` grows until it is closed.

```sh
sqlite3 -readonly experiments/<folder>/experiment.sqlite \
  "SELECT dev, device_id, name, joined_at FROM devices;"
# The `samples` view: one row per value, readable reactor name, clock
# corrections applied, `epoch` (as in the CSV export):
sqlite3 -readonly -header -csv experiments/<folder>/experiment.sqlite \
  "SELECT * FROM samples WHERE variable = 'od.value' ORDER BY device_id, seq;" > od.csv
# Events:
sqlite3 -readonly experiments/<folder>/experiment.sqlite \
  "SELECT dev, seq, t_wall, source, event, data FROM records WHERE event IS NOT NULL;"
```
```python
import sqlite3, pandas as pd
con = sqlite3.connect("file:experiment.sqlite?mode=ro", uri=True)
df = pd.read_sql("SELECT * FROM samples", con)
con.close()
```
The device has no `sqlite3` binary. A plain file copy of a database in use
can be inconsistent: copy it after the experiment ended (the WAL is then
empty and only `experiment.sqlite` matters), or use `chibioctl export` (CSV)
while it runs.

## Device directories

| Path | Use |
|---|---|
| `/root/chibio/dev/<branch>/bin/`, `…/tests/` | your binaries and test binaries |
| `/root/chibio/dev/<branch>/…` | experiments/state of your test runs (pass explicit paths) |
| `/tmp/chibio/` | development socket directory (`CHIBIO_SOCKET_DIR`) |
| `/tmp/chibio-hw.lock` | the hardware lock |
| `/root/chibio/bin/` | the binaries of the systemd units |
| `/root/chibio/data/` | the units' data directory (`CHIBIO_DATA_DIR`) |
| `/root/chibio/scripts/std/` | the units' system script library (`CHIBIO_SYSTEM_SCRIPT_DIR`) |
| `/etc/default/chibiosq` | the units' configuration on this device (user manual, section 8.4) |

## Branching

See [`CLAUDE.md`](../CLAUDE.md), "Branching" and "Working as one of
several parallel agents". In short:

* `master` is the integration branch. Each work package is done on its own
  branch `rust-wp-<n>-<topic>`, in its own worktree, created from `master`.
* Commit on your branch; don't merge into `master` and don't push: the
  coordinating session does that.
* Only touch your own crates. Changes to the shared contracts (the
  `chibio-api` crate, `chibio-clock`'s `Clock` trait, and
  [design.md](design.md), [hal.md](hal.md) and
  [controlscripts.md](controlscripts.md)) need the user's sign-off:
  describe them in your report instead of making them silently.
* `legacy` holds the legacy code; don't change it. `legacy_harness` adds the
  harness that exports `tests/fixtures/` from it.
