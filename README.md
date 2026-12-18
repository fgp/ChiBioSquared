# ChiBioSquared

[![CI](https://github.com/fgp/ChiBioSquared/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/fgp/ChiBioSquared/actions/workflows/ci.yml?query=branch%3Amaster)

ChiBioSquared is new control software for the
[Chi.Bio](https://chi.bio) bioreactor platform. It is a ground-up rewrite
of the original Chi.Bio operating system, with two goals: to be easier to use,
and to be easy for users to extend.

It runs on the Chi.Bio controller: a BeagleBone Black (Debian 10, armhf)
driving up to eight reactors, each with a heater, a stirrer, four
peristaltic pumps, LEDs, a UV LED, a 650 nm laser, a spectrometer and three
thermometers.

> **Status:** alpha, under active development; not yet installed on
> production devices. The current pre-release is
> [v0.9.0-alpha.2](https://github.com/fgp/ChiBioSquared/releases). The
> release and packaging machinery (release workflow, apt repository, OS
> image) is new and still settling in: the OS image has never been booted
> on real hardware, and a release may not yet carry every asset described
> below. The original (legacy) Python software, which is what runs on
> Chi.Bio devices today, is available on the `legacy` branch.

## What it does

* **Web interface.** Monitor and control all reactors from a browser: a
  Dashboard with every reactor, a page per reactor with live values and
  plots, manual control of the stirrer, pumps and LEDs, and a system page.
* **Control scripts.** Temperature control, optical density (OD) regulation
  (turbidostat and chemostat) and measurements are
  all small scripts. Ready-made standard scripts cover the usual
  experiments. You can switch scripts on and off individually, change their
  settings while an experiment runs, and copy and modify them or write your
  own, for example to run a custom light schedule. A script can be tested
  against the simulator, running hours of experiment in seconds, before it
  touches a real culture.
* **Calibration.** The OD calibration is part of the workflow and is done
  from the web interface.
* **Experiments and history.** Everything that happens in an experiment is
  recorded: measurements, settings, and the events (such as a script being
  switched on). You can plot the full history, even for long experiments, and
  export it as CSV files for further analysis.
* **`chibioctl`.** A command-line tool that does everything the web interface
  does, for scripting and automation.
* **Safety.** The heater is protected by limits that no script or user can
  override: a maximum temperature, a cut-off when the vial gets too hot, and
  automatic switch-off if the software stops responding. If a program
  crashes, the other reactors keep running, and a restarted reactor picks its
  experiment up where it left off.
* **Simulation.** The whole system also runs on a simulated reactor, without
  any hardware. This is good for trying things out, learning the interface and
  testing scripts.

## Installing on a controller

The software is one Debian package, `chibiosq`, for the controller
(BeagleBone Black, Debian 10, armhf). It holds the whole stack: the control
services, the web interface, the shipped control scripts and `chibioctl`.
About 8 MB as a `.deb`, about 35 MB installed. All commands below are run as
root on the controller.

### From the apt repository

The packages of all releases are in a signed apt repository,
<https://fgp.github.io/ChiBioSquared/debian/>. Suite `stable` has the final
releases, `testing` also the alpha, beta and rc pre-releases — so for now,
while there are only pre-releases, use `testing`:

```sh
curl -fsSL -o /usr/share/keyrings/chibiosq-archive-keyring.gpg \
  https://fgp.github.io/ChiBioSquared/debian/chibiosq-archive-keyring.gpg
echo 'deb [arch=armhf signed-by=/usr/share/keyrings/chibiosq-archive-keyring.gpg] https://fgp.github.io/ChiBioSquared/debian testing main' \
  > /etc/apt/sources.list.d/chibiosq.list
apt update && apt install chibiosq
```

The signing key's fingerprint is
`D6FA 6D0C C194 AC94 16BE  39D1 0AF8 02CC D3A7 6978`; its public key is also
in this repository, in [deploy/apt/](deploy/apt/). Once the sources file is
in place, `apt upgrade` upgrades the Chi.Bio software too, so run it only
between experiments.

### From a downloaded `.deb`

Every release on GitHub has the package attached. Download
`chibiosq_<version>_armhf.deb`, copy it to the controller, and:

```sh
apt install ./chibiosq_0.9.0~alpha.2_armhf.deb
```

The `./` matters: it makes apt read the file instead of looking the name up
in the repositories. A pre-release has a Debian version with a `~`
(`0.9.0-alpha.2` becomes `0.9.0~alpha.2`, so that it sorts before the final
release); a browser may save the file with the `~` written as a `.`.

### What installation does

It creates the data directory `/var/lib/chibiosq`, and enables and starts
two systemd services: `chibiosq.service` (the control stack) and
`chibiosq-web.service` (the web interface, port 5000 by default, so
`http://chibio.local:5000/`). To avoid interrupting a running experiment of
the legacy software, it does neither while the legacy service
`chibio-legacy` is enabled or running, and says so. Switch over when no
legacy experiment runs:

```sh
systemctl disable --now chibio-legacy
systemctl enable --now chibiosq chibiosq-web
```

Settings (listen address and port, data and script directories, commit
interval) go into `/etc/default/chibiosq`. Upgrading (`apt upgrade`, or
`apt install ./chibiosq_<new>_armhf.deb`) stops the services, replaces the
programs and starts them again: do it only between experiments, because an
experiment in progress does not survive a version change, and while the
software is young a new version may not read an older version's
experiments. `apt remove` keeps your configuration and data;
`apt purge` removes the configuration but still keeps `/var/lib/chibiosq`.

The details — the full table of installed paths, every setting, logging, and
removal — are in the user manual,
[docs/usermanual.md](docs/usermanual.md), section 8.

### From the OS image

A complete SD card image, `chibiosq-os-<version>.img.xz` (about 150 MB), is
attached to the latest final release: the 2021 Chi.Bio OS image (Debian 10,
kernel 4.19.94-ti-r61) with the package installed, the web interface on port
80 and the legacy software removed. It is an eMMC flasher — booting it
**erases the controller** — and no final release exists yet, so there is no
image to download at the moment. See
[docs/usermanual.md](docs/usermanual.md), sections 8.5 and 8.6.

## Trying it out without hardware

You need a Rust toolchain (see [rustup.rs](https://rustup.rs)). On any
computer, no hardware needed:

```sh
cargo build --bins
target/debug/chibio-supervisor --backend sim --sim-reactors M0,M2 \
    --socket-dir /tmp/chibio --data-dir /tmp/chibio-data --script-dir scripts
# in a second terminal:
export CHIBIO_SOCKET_DIR=/tmp/chibio
target/debug/chibioctl experiment create "my first experiment"
target/debug/chibioctl reactor M0 join --std
target/debug/chibio-web          # the web interface: http://localhost:5000
```

An experiment can only be created when the clock is known to be right. Where
systemd does not report the clock as NTP-synchronised (macOS, containers),
`experiment create` answers "the clock is unconfirmed": add
`--ntp-flag <an existing file>` to the supervisor's command line to make it
treat the clock as synchronised.

## Building from source

Cross-compiling for the controller needs the `armv7-unknown-linux-musleabihf`
target, `cargo-zigbuild` and zig; the binaries are static musl builds, and
nothing is ever compiled on the device.

```sh
cargo build && cargo test            # on the host
deploy/build.sh                      # all binaries for the device
deploy/build-deb.sh                  # -> target/deb/chibiosq_<version>_armhf.deb
deploy/deploy.sh                     # a development deploy over ssh
```

The OS image is built in two stages, from a published base image
(`deploy/build-base.sh`, `deploy/build-image.sh`, checked by
`deploy/check-image.sh`). All of this, including the toolchain set-up and
how to run the tests on the device, is in
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## The parts

Everything runs on the controller as separate processes that talk over Unix
sockets; there is no shared memory and no database shared between writers.

| | |
|---|---|
| `chibio-supervisor` | starts and watches all other processes, tracks whether the clock can be trusted, and publishes the system state |
| `chibio-hal` | the only process allowed on the I2C bus: drivers, leases and the safety limits (temperature ceiling, cut-off, output time-to-live), and the watchdog pin that keeps the reactors powered |
| `chibio-reactor` | one process per reactor: the variable store, the control scripts and their runtime. Each reactor is its own fault domain |
| `chibio-datalogger` | writes the experiment database (SQLite) and serves the live data stream |
| `chibio-manager` | the experiment lifecycle (create, join, resume, end), history and queries; the only process the outside clients talk to |
| `chibio-web` | the web service: serves the browser app and translates HTTP and SSE into manager calls. Stateless, restartable at any time, and holds no business logic |
| `chibioctl` | the command line, against the same API |
| control scripts | the control loops themselves, in [Rhai](https://rhai.rs): `scripts/std/` holds thermostat, chemostat, od, turbidostat, zigzag, fluorescence and legacy_control |

The crates are listed with their responsibilities in
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md); the process diagram and the
reasoning are in [docs/design.md](docs/design.md), section 1.4.

## Documentation

* Hardware, assembly and the original software guide: <https://chi.bio>
* For users: [docs/usermanual.md](docs/usermanual.md) — the web interface,
  `chibioctl`, the control scripts, data and export, installation and system
  set-up, troubleshooting.
* For developers: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) (building,
  testing, packaging, deploying),
  [docs/controlscripts.md](docs/controlscripts.md) (writing scripts),
  [docs/design.md](docs/design.md) (software design and safety),
  [docs/hal.md](docs/hal.md) (hardware layer),
  [docs/rpc-methods.md](docs/rpc-methods.md) (the method tables) and
  [docs/kernel.md](docs/kernel.md) (the device's kernel).
* State of the work: [docs/openissues.md](docs/openissues.md) (known
  problems) and [docs/todos.md](docs/todos.md) (planned work).

## Relation to the legacy software

The legacy Chi.Bio software (`app.py`, Python) is on the `legacy` branch and
is described in
[docs/legacy-architecture.md](docs/legacy-architecture.md). It is what runs
on Chi.Bio devices today. ChiBioSquared is deliberately not compatible with
it: not with its data files and not with its HTTP interface. The control
loops, however, follow the legacy ones closely — the same thermostat, OD
regulation, pump and LED sequences and measurement procedures, quirks
included — so that a culture behaves the same under both.

## License

GPL-3.0-only: see [LICENSE](LICENSE).
