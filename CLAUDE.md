# Chi.Bio OS — notes for agents

This repository (`master`, work packages on `rust-wp-*` branches) holds the
Rust rewrite (ChiBioSquared). Its design is described in
[docs/design.md](docs/design.md), [docs/hal.md](docs/hal.md) and
[docs/controlscripts.md](docs/controlscripts.md) (the stirring monitor in
[docs/stirring_monitor.md](docs/stirring_monitor.md)); the user's view in
[docs/usermanual.md](docs/usermanual.md). The legacy system is described in
[docs/legacy-architecture.md](docs/legacy-architecture.md). Read the design
and the legacy architecture before you start a work package. How to build
and test is in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md), how to trace the
I2C bus on the device in [docs/debugging](docs/debugging/README.md). Known problems are
in [docs/openissues.md](docs/openissues.md), planned work in
[docs/todos.md](docs/todos.md).

## ⚠️ The device is real lab hardware ⚠️
**Before doing anything on the device** — `ssh chibio`, deploying binaries,
running tests or the stack there, actuating a reactor, touching its systemd
units or clock — **load the `deploy-and-run-on-device` skill**
([.claude/skills/deploy-and-run-on-device/SKILL.md](.claude/skills/deploy-and-run-on-device/SKILL.md))
and follow it. The non-negotiable core, in case you read nothing else:
- **Heater:** never on for more than 1 s until regulation is proven; target
  never above 37 °C; the software itself allows 65 °C (its 70 °C
  cut-off, the heater TTL and the hardware watchdog are the backstops; no
  separate cut-off process is needed); heater off when a test ends; short TTL.
- **All actuators:** only the legacy values and sequences (`app.py` on
  `legacy`); stirring 0.5 in tests with the legacy spin-up; never change PWM
  frequencies; pumps only a few seconds (tubing unconnected).
- **Permissions:** nothing outside `/root/chibio`, `/tmp`, the -dev units
  (`/etc/systemd/system/chibiosq-dev.service`, `chibiosq-web-dev.service`)
  and `/etc/default/chibiosq-dev` without the user's explicit, per-change
  permission. Never touch `/root/chibio.old*`.
- **Test deployments go to `/root/chibio` and run under the -dev units**
  (test data in `/root/chibio/data`). The real experiments are in
  `/var/lib/chibiosq`, run by the package's `chibiosq` units: never touch
  that data, and don't stop or start those units without asking.
- **Hardware lock:** anything touching I2C/GPIO holds `/tmp/chibio-hw.lock`;
  only one stack drives the bus at a time.

## Design assumptions
- **No compatibility, for now.** This is new software with no installed
  base: don't spend effort on forward or backward compatibility of
  anything (database schemas and migrations, checkpoints, RPC and HTTP
  APIs, config files, scripts written for an older version). Change
  formats freely; old data and old experiments may become unreadable.
  This will change once the software is in production use.
- **No compatibility shims between components or sessions either.** When
  your change breaks another component that someone else works on (e.g.
  `chibio-web` for the web UI), don't add adapters, deprecated aliases or
  stub fixes for it: make the change, and tell the session or agent that
  owns it what broke and what to change. When someone else's change breaks
  your work, adapt your side.
- **No software upgrades during an experiment.** The software is updated
  only between experiments, so in-flight state (checkpoints, timers, script
  state) never needs to survive a version change, even later.

- **The web UI holds no business logic.** It shows controller variables
  (current values, and their history for plotting) and acts only through
  the same control API that scripts and `chibioctl` use. It does not read
  event logs or records to derive state. Anything it wants to show must be
  declared by a script or published by the backend; a feature that needs
  more is proposed as a backend extension (a todo), not worked around in
  the UI.

- **Keep legacy quirks, drop our own fuss.** Control loops and device
  handling stay close to the legacy code (thermostat, OD regulation, pump
  and LED sequences, measurement procedures), including quirky logic: it
  very often fixes a real bug or hardware issue. Extra checks, filters and
  special cases that the rewrite invented without such a reason (and that
  no design goal requires) go. Suspected improvements to legacy logic go
  to docs/todos.md; don't change the behaviour for now.
  "Close to legacy" means: given similar culture behaviour, legacy and the
  rewrite produce identical or very similar control output (similar
  within typical measurement noise and timing imprecision, not
  bit-perfect). The code structure may differ.

## Branching
- `master` is the integration branch. Do each work package on its own branch
  created from `master` (e.g. `rust-wp-2.1-rpc`), in its own worktree.
- Merge back into `master` only when the package's "Done" criteria (from its
  task description or its entry in docs/todos.md) are met and its tests
  pass.
- Changes to the Phase 1 contracts (shared types and traits) need the user's
  sign-off.
- `legacy` holds the legacy Python code (`app.py`), which still runs on the
  device until the cutover. Don't change it.

## Working as one of several parallel agents
- **Your branch.** Work only on your own feature branch (`rust-wp-<n>-<topic>`)
  in your own worktree. Commit there. **Don't merge into `master` and don't
  push**; the coordinating session does that.
- **Your crates.** Only touch the crates and files your work package owns. If
  you need a change to a shared contract (`chibio-api`, docs/design.md,
  docs/hal.md, docs/controlscripts.md), don't make it silently.
  Describe it in your final report.
- **The device is shared** with other agents: see the skill (hardware lock,
  your own directory `/root/chibio/dev/<your-branch>/`).
- **The final report** to the coordinator lists: the branch, the commits, what
  is done, which tests ran and where (host or device), any deviations from
  the plan or contracts, and what is left open.
