---
name: deploy-and-run-on-device
description: Rules and procedures for working on the real Chi.Bio device (BeagleBone, `ssh chibio`). Load BEFORE any action that touches the device — ssh, cross-compiling for armv7 and deploying binaries, running test binaries or hardware (HIL) tests there, starting the HAL/supervisor/web stack or its systemd units, actuating reactors (heater, stirrer, LEDs, laser, pumps), or changing the device clock. Covers heater safety, the legacy actuator envelope, permissions, the shared hardware lock, the watchdog, and the build/deploy/test scripts.
---

# Deploying and running on the Chi.Bio device

This is real lab hardware, and you usually work unsupervised. The safety rules
below are not optional and take precedence over any task instruction. CLI
options of the binaries are in [docs/DEVELOPMENT.md](../../../docs/DEVELOPMENT.md);
the safety design in [docs/hal.md](../../../docs/hal.md) and
[docs/design.md](../../../docs/design.md), "Safety".

## 1. ⚠️ HEATER SAFETY — READ THIS FIRST ⚠️
**Be very careful with the heater. A mistake can burn out the heating
element.**
- **Never switch the heater on for more than 1 second** until you have proven
  that temperature regulation works. Before any longer heating, check that:
  - the temperature sensors (IR, internal, external) give plausible values;
  - those values respond to heating;
  - the control loop actually reduces the heater output as the temperature
    approaches the target.
- **Regulation is proven** for the standard `thermostat` script
  on M0 and M2 (soak, 2026-12-09: 6.7 h at 30 °C,
  IR 29.7–30.2 °C; docs/measurements/validation-2026-12-09.md §1). Regulated runs of that script at
  any target up to 37 °C are therefore allowed, as long as the other points
  below hold (short TTL, nothing left running). The
  1-second rule still applies to new heating code. By the user's decision
  (2026-12-10) **all three reactors have the same limits**, including the
  third one, which the soak did not cover.
- **The target temperature must never exceed 37 °C.** You work unsupervised
  and the device isn't monitored.
  - The software allows set-points of 0–65 °C (legacy: 50), and the HAL cuts
    off only at 70 °C. Nothing else enforces the 37 °C for you.
- **Backstops:** the HAL's cut-off (heater locked above 70 °C),
  the heater TTL and the hardware watchdog (a stopped or killed HAL stops
  toggling it, and the reactors lose power within about 2 s). No separate
  cut-off process is needed (user decision, 2026-12-10). Still:
  - switch the heater off when the test ends, errors or is interrupted;
  - always set the heater with a short TTL, so the HAL switches it off by
    itself if your code dies.
- **Start with low duty cycles.** Watch the temperature throughout, and never
  leave the heater running unattended or after a test finishes.
- **If anything looks wrong,** switch the heater off at once
  (`chibioctl hal all-off <dev>`, or stop the stack), then tell the user.

## 2. ⚠️ ALL ACTUATORS: STAY WITHIN THE LEGACY RANGES ⚠️
**The hardware is not fool-proof. Over-driving it can destroy it.** Only use
values and sequences that the legacy software (`app.py` on the `legacy` branch) uses. The
HAL enforces these in code (docs/hal.md, "Safety limits and actuator
envelope"); `chibio-hal-client` additionally enforces the test limits below.
`chibioctl` does **not**.
- **Stirring:** in tests use the legacy default level **0.5**; never exceed
  the legacy maximum of 1.0. Always start with the legacy spin-up (1.0 for
  1.5 s, then the target; the HAL does this). Don't run high levels for long,
  and don't switch it on and off rapidly.
- **PWM frequencies:** never change them. Reactor PCA9685 prescale `0x03`
  (≈1526 Hz); pump board `0x1e` (≈200 Hz).
- **Laser:** always the legacy DAC scaling `sf = 0.303`.
- **PWM duties:** always within [0, 1]. Pumps ∈ [-1, 1], and **only for a few
  seconds** — the tubing isn't connected.
- **No UV** in tests.
- **Anything not covered here:** if you're unsure whether a value or sequence
  is safe, look at what the legacy code does. If it doesn't do it, ask the
  user first.

## 3. The device
- **Access:** `ssh chibio` (user root, key `~/.ssh/chibio.id_ed25519`) logs in on the BeagleBone Black (Debian 10,
  armv7, 1 core, 483 MB RAM, no swap). `ssh -A chibio` forwards the agent for
  GitHub access. The login prints a banner; filter it out of parsed output.
  `chibio` is a proper hostname, so use it for HTTP from the dev machine too
  (`chibio` = 10.42.0.2; the service web UI at `http://chibio/`, port 80
  on this device; a dev `chibio-web` on another port, e.g. its default 5000).
- `/root/chibio` holds only the deployed software (since 2026-12-12; it was a
  git checkout before, now there is no `.git` and no source tree):
  `bin/` (the stripped release binaries, from `deploy/deploy.sh --dest
  /root/chibio/bin`), `scripts/std/` (the system script library of the
  units), `data/` (the units' data directory: `state/`, `experiments/`,
  `scripts/` for user scripts; since 2026-12-14), the legacy Python
  software (`app.py`, `templates/`, `static/`, `setup.sh`, `cb.sh`,
  `Adafruit_BBIO-1.2.0.tar.gz`, `README.md`; kept for now), and `dev/<branch>/`
  for tests. Keep it that way: deploy with the scripts in `deploy/`, never by
  copying sources or cloning a repository there; remove a branch's `dev/`
  directory when its tests are done. The
  legacy software runs from it through `chibio-legacy.service`
  (`/etc/systemd/system/chibio-legacy.service`; called `chibio.service` until
  2026-12-10), which is **disabled**: it doesn't start at boot.
- Old data lives in `/root/chibio.old*` (not repositories). **Never modify or
  delete it.**
- **Reactors:** three (2026-12-10), device IDs `63513592342893957734` (slot
  M0), `12296622731729157794` (M3; before the move, M2) and
  `49163623021729157794` (M4; before, M0). Reactors get re-plugged, so check
  the slots first (`chibio-hal-client devices`).
  The standing actuation permission (§5) covers **every connected reactor**,
  each under the same safety rules (§1, §2).
- **⚠️ The hardware watchdog powers the reactors.** If nobody toggles P8_11
  (`gpio45`), the watchdog cuts power to all reactors and the I2C bus jams
  (`ETIMEDOUT`/`EBUSY`, "timeout waiting for bus ready" in dmesg). The HAL
  toggles it (legacy timing: high 50 ms, low 150 ms; 2 s boot wait). Any
  hardware access *without* the HAL must toggle it itself, continuously,
  and wait 2–3 s before touching I2C. When toggling stops, reactors lose power
  — a safe state (PWM chips reset with all outputs off).
- **GPIO:** `gpio45` watchdog, `gpio47` multiplexer RESET (keep high),
  `gpio27` D-latch (high). All are exported as outputs.

## 4. Sharing the device
Several agents may use the device at the same time.
- **Hardware lock.** Anything touching I2C or GPIO must hold
  `/tmp/chibio-hw.lock`: `flock /tmp/chibio-hw.lock <cmd>` (or `flock -w 600`).
  `chibio-hal` takes the lock itself for its lifetime and refuses to start if
  it is held. Pure test binaries (FakeBus, serde, logic) need no lock.
- **Only one stack drives the bus.** Never run the legacy `chibio-legacy` service, a
  `chibio-hal`, or a hardware test concurrently. Check before you start:
  `systemctl is-active chibio-legacy chibiosq; pgrep -a 'chibio-|app.py|gunicorn'`.
- **Your directory:** `/root/chibio/dev/<your-branch>/`. Its reports and data go
  to the dev machine (§6a). Use `/tmp` for small throwaway files (it is on the
  flash). Don't change the deployed files in `/root/chibio` unless your task
  says so.

## 5. Permissions
### Allowed without asking
- Running test code and the new binaries on the device, under `/root/chibio`
  (e.g. `/root/chibio/bin/`, `/root/chibio/dev/<branch>/`) and `/tmp`.
- `systemctl stop|start|status chibio-legacy` (the legacy service). It is
  disabled, so it normally isn't running; **if it is, stop it at the start of
  your work and leave it stopped.** Don't enable it without asking.
- Unit files named `chibiosq*.service` (`chibiosq.service`, `chibiosq-web.service`;
  until 2026-12-14 `chibio-control.service`, `chibio-web.service`; not the
  legacy `chibio-legacy.service`, which keeps its name) in `/etc/systemd/system/`,
  `systemctl daemon-reload`, and starting/stopping/restarting those units.
- Rebooting — allowed, but **avoid it** (see §8).
- The system clock (`date -s`, `clock_settime`, stopping/starting
  `systemd-timesyncd`) for clock-trust tests. Restore an NTP-synchronised
  clock afterwards (`systemctl start systemd-timesyncd`, check `timedatectl`).
  Don't change the timesyncd configuration.
- Actuation **on any connected reactor** (granted 2026-12-09; each reactor
  under the same precautions): stirring within §2, the heater strictly per §1, pumps
  for a few seconds at a time.
- On the local machine: Rust tooling and crates as needed.

### Needs the user's explicit permission, every time
Any change outside `/root/chibio`, `/tmp` and the `chibiosq*` unit files:
packages, other systemd units, the rest of `/etc`, users, network settings,
system-wide pip, and disabling/enabling the legacy `chibio-legacy.service`. Ask;
don't invent workarounds. Each approval covers only that one change.

## 6. Building and deploying
Cross target `armv7-unknown-linux-musleabihf` (static musl), built with
`cargo zigbuild`. The scripts in `deploy/` set up the environment
(`deploy/env.sh`):
- `~/.cargo/bin` (cargo-zigbuild) may not be on PATH — the scripts add it.
- zig is a snap with a read-only lib dir: `ZIG_LIB_DIR` must point to the
  writable shared copy `~/.cache/chibio/zig-lib` (created on demand by
  `env.sh`, ~185 MB: `cp -r /snap/zig/current/lib ~/.cache/chibio/zig-lib`).

```bash
deploy/build.sh                              # all release binaries for armv7
deploy/deploy.sh                             # build + copy to chibio:/root/chibio/dev/<branch>/bin/
deploy/deploy.sh --no-build --dest /root/chibio/bin   # the location the systemd units use
deploy/device-test.sh -p chibio-api          # cross-build test binaries, copy, run on the device
CHIBIO_TEST_WRAP="flock -w 600 /tmp/chibio-hw.lock" deploy/device-test.sh -p chibio-hal -- --ignored
```
Env overrides: `CHIBIO_HOST` (default `chibio`), `CHIBIO_DEVICE_DIR` (default
`/root/chibio/dev/<branch>`). The scripts refuse destinations outside
`/root/chibio`. Hardware tests are `#[ignore]`d by default.

Before replacing binaries that a running service uses, stop that service.

## 6a. Test data goes off the device (sshfs)
**Tests on the device write their reports, logs and stack data to a directory
of the dev machine, mounted on the device with sshfs** (user decision,
2026-12-12). That spares the flash (a test stack writes some 5 KB/s, ~450 MB
a day) and keeps the small disk (~1 GB free) from filling. `/tmp` on the
device is on the flash too; only `/run` and `/dev/shm` are RAM.
- `sshfs` is installed on the device (2026-12-12). The dev machine has no
  `sshd`/`sftp-server`, and the device can't log in to it: use sshfs's slave
  mode over the ordinary `ssh chibio` connection. `sftp-server` comes from the
  Ubuntu package, unpacked without installing it:
  ```bash
  mkdir -p $SCRATCH/sftp && cd $SCRATCH/sftp && apt download openssh-sftp-server && dpkg-deb -x openssh-sftp-server_*.deb x
  ```
- Mount over the branch's report directory (where `deploy/fault-campaign.sh`
  writes; the campaign keeps its stacks' data under it), as a background
  task that runs as long as the test:
  ```bash
  H=<dir on the dev machine>; F=$SCRATCH/sftp.fifo; mkfifo $F
  $SCRATCH/sftp/x/usr/lib/openssh/sftp-server -d $H < $F \
    | ssh -o ServerAliveInterval=15 -o ServerAliveCountMax=8 chibio \
      "sshfs -f -o slave -o nonempty -o cache=no -o idmap=none :$H /root/chibio/dev/<branch>/report" > $F
  ```
  Check with `mount | grep sshfs` on the device and a test write; SQLite (WAL)
  works on it.
- The dev machine must stay awake and connected for the whole test: if the
  link drops, the stack can't write and the test fails. For any long test,
  take a sleep lock yourself, as a background task that outlasts the test
  (works without root):
  `systemd-inhibit --what=sleep:idle --who=chibio-test --why="device test" --mode=block sleep <seconds>`;
  check with `systemd-inhibit --list`, stop the task when the test is done.
- When the test is done, stop the background task (the mount goes with it;
  else `fusermount -u` on the device).
- **Packages on the device:** never `apt-get -y`. Simulate (`apt-get install
  -s`), show the user what would change, and install only after their OK.

## 7. Running the stack on the device
**Ad hoc (development):** stop the legacy service, then run the supervisor;
it spawns `chibio-hal` (which takes the lock and toggles the watchdog),
`chibio-datalogger`, one `chibio-reactor` per device and `chibio-manager`,
all from its own directory.
```bash
ssh chibio 'systemctl stop chibio-legacy; D=/root/chibio/dev/<branch>; \
  $D/bin/chibio-supervisor --backend real --socket-dir /tmp/chibio \
  --data-dir $D/data --script-dir $D/scripts'
```
**⚠️ The starvation watchdog** (design.md 11.7) runs in every supervisor:
if the stack's real-time threads get no CPU for 25–35 s, it reboots the
BeagleBone. `chibiosq.service` also arms the board's hardware watchdog
(`--watchdog-device /dev/watchdog0`): stopping that service with
`systemctl stop` disarms it; a `kill -9` of its supervisor leaves it armed
until systemd's restart. Never pass `--watchdog-device` to a supervisor
you start by hand: after a `kill -9` the board would reset 60 s later.

Or the HAL alone: `chibio-hal --backend real --socket-dir /tmp/chibio`, with
`chibio-hal-client` / `chibioctl hal …` against it. Keep socket paths short.

**As services:** `deploy/chibiosq.service` (supervisor, sockets in
`/run/chibio`, binaries from `/root/chibio/bin`,
`Conflicts=chibio-legacy.service`) and `deploy/chibiosq-web.service`. They
are installed and **enabled** (since 2026-12-14): the device boots into the
new stack, so it is normally running. Stop it (`systemctl stop chibiosq-web
chibiosq`) before running your own stack or hardware tests, and start it
again when you are done. Don't disable them, or enable the legacy service,
without asking. Both read `/etc/default/chibiosq` (example:
`deploy/chibiosq.default`; usermanual §8.4), which on this device sets
the values that differ from the units' defaults:
```
CHIBIO_LISTEN=0.0.0.0:80                       # unit default 0.0.0.0:5000
CHIBIO_DATA_DIR=/root/chibio/data              # unit default /var/lib/chibiosq
CHIBIO_SYSTEM_SCRIPT_DIR=/root/chibio/scripts  # unit default /usr/lib/chibiosq/scripts
```
Keep it that way (set up with these values on the user's instruction, 2026-12-14; it is
outside `/root/chibio`, so other changes to it need permission). Change the
data directory only when no experiment is current. `chibioctl` doesn't read
the file: its offline commands need `--data-dir /root/chibio/data`.
```bash
scp deploy/chibiosq*.service chibio:/etc/systemd/system/ && ssh chibio systemctl daemon-reload
ssh chibio 'systemctl start chibiosq chibiosq-web'
ssh chibio 'journalctl -u chibiosq -u chibiosq-web -f'
```

**Typical exercise** (thermostat only, no pumping; see `chibioctl --help`):
```bash
C="chibioctl --socket-dir /run/chibio"
$C experiment create "test"
$C reactor M0 join --script thermostat=std/thermostat.rhai
$C reactor M0 set thermostat.target 30
$C reactor M0 activate thermostat
$C reactor M0 set hw.stir.level 0.5 --hold      # manual session, released on Ctrl-C
$C reactor M0 records --tail --limit 20
$C reactor M0 all-off; $C experiment end
```
A run with the std thermostat heats: §1 applies (target ≤ 37 °C,
watch the temperature). Set `thermostat.target` at or below the
ambient temperature unless regulation is the thing under test. The
turbidostat pumps only once the `od` script has calibrated.

## 8. Rebooting
Only when nothing else helps (e.g. a wedged I2C bus or kernel driver).
- **Before:** stop the new stack (heater and pumps off); don't leave anything
  important only in `/tmp`.
- **After:** ssh usually returns within ~1 minute, but can take much longer.
  Retry for **at least 30 minutes** (every 30 s at first, then every few
  minutes) before reporting the device as unreachable.
- **Once back:** check that `chibiosq` and `chibiosq-web` started (they are
  enabled) and the legacy service did not (it is disabled). The
  clock may be wrong until NTP syncs.

## 9. When you finish
- Stop everything you started (stack, monitors, `journalctl -f`, test loops)
  unless the user asked for it to keep running. Leave the heater, stirrer and
  pumps off.
- Leave the legacy service stopped, `chibiosq` and `chibiosq-web` running
  (start them again if you stopped them), and the clock NTP-synchronised.
- Report what ran where (host or device), and anything that looked wrong.
