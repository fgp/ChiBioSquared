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
  overview of every reactor, a page per reactor with live values and plots,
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

## Trying it out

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
