# ChiBioSquared

[![CI](https://github.com/fgp/ChiBioSquared/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/fgp/ChiBioSquared/actions/workflows/ci.yml?query=branch%3Amaster)

ChiBioSquared is new control software for the
[Chi.Bio](https://chi.bio) bioreactor platform. It is a ground-up rewrite
of the original Chi.Bio operating system, with two goals: to be easier to use,
and to be easy for users to extend.

> **Status:** under active development; not yet installed on production
> devices. The original (legacy) Python software, which is what runs on
> Chi.Bio devices today, is available on the `legacy` branch.

## What it does

* **Web interface.** Monitor and control all reactors from a browser: an
  Dashboard with every reactor, a page per reactor with live values and plots,
  manual control of the stirrer, pumps and LEDs, and a system page.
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
About 8 MB as a `.deb`, about 35 MB installed. The commands below are run as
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
apt install ./chibiosq_0.9.0.alpha.2_armhf.deb
```

The `./` matters: it makes apt read the file instead of looking the name up
in the repositories. A pre-release has a Debian version with a `~`
(`0.9.0-alpha.2` becomes `0.9.0~alpha.2`, so that it sorts before the final
release), but the attached file's name writes that `~` as a `.`; the
version apt reports after installing is the one with the `~`.

### What installation does

It creates the data directory `/var/lib/chibiosq`, and enables and starts
two systemd services: `chibiosq.service` (the control stack) and
`chibiosq-web.service` (the web interface, port 5000 by default, so
`http://chibio.local:5000/`).

Settings (listen address and port, data and script directories, commit
interval) go into `/etc/default/chibiosq`. Upgrading (`apt upgrade`, or
`apt install ./chibiosq_<new>_armhf.deb`) stops the services, replaces the
programs and starts them again: do it only between experiments, because an
experiment in progress does not survive a version change, and while the
software is young a new version may not read an older version's
experiments. `apt remove` keeps your configuration and data; `apt purge`
removes the configuration but still keeps `/var/lib/chibiosq`.

The details — the full table of installed paths, every setting, logging and
removal — are in the user manual,
[docs/usermanual.md](docs/usermanual.md), section 8.

## Trying it out without Chi.Bio hardware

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

The details, including the web interface and how to run on a real device, are
in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## More

* Hardware, assembly and the original software guide: <https://chi.bio>
* For users: [docs/usermanual.md](docs/usermanual.md) (web interface,
  chibioctl, control scripts in brief).
* For developers: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) (building, testing,
  running), [docs/controlscripts.md](docs/controlscripts.md) (writing scripts),
  [docs/design.md](docs/design.md) (software design and safety) and
  [docs/hal.md](docs/hal.md) (hardware layer).

## License

GPL-3.0-only: see [LICENSE](LICENSE).

The control scripts and device handling follow the behaviour of the legacy
Chi.Bio software by Harrison Steel (<https://github.com/HarrisonSteel/ChiBio>),
which is under the following notice:

```
MIT License

Copyright (c) 2019 HarrisonSteel

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
