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
  chibio-cq/            the command queue: SOCK_SEQPACKET transport, MessagePack
                        codec, servers and clients, real-time priorities
                        (`rt`), mimalloc as global allocator, the services'
                        method tables (docs/rpc-methods.md)                (lib)
  chibio-manager/       the manager: the experiment lifecycle, joins and
                        resumes, live state and `watch_next`, history and
                        queries; tarpc/JSON services for the outside
                        clients (web, chibioctl); bin `chibio-manager`,
                        also its `--offline` mode                          (lib + bin)
  chibio-hal-core/      backend-independent HAL logic: leases, interlock,
                        envelope, fault model, watchdog policy             (lib)
  chibio-hal/           real backend and drivers; bins `chibio-hal`,
                        `chibio-hal-client`                               (lib + bins)
  chibio-sim/           simulator backend with fault injection             (lib)
  chibio-store-read/    read-only access to experiment databases (records,
                        history, stored state)                             (lib)
  chibio-datalogger/    the data stream: board, committer, subscriptions,
                        the write side of experiment databases (`db`);
                        bin `chibio-datalogger`                            (lib + bin)
  chibio-script/        the Rhai engine and the loader of a script's top
                        level: declarations, configuration checks, the
                        script library                                     (lib)
  chibio-control/       the reactor process: variable store, adapters,
                        Rhai runtime, the reactor; bin `chibio-reactor`    (lib + bin)
  chibio-supervisor/    bin `chibio-supervisor`: starts and watches the
                        processes, clock trust, system state               (bin)
  chibio-web/           bin `chibio-web`: web service, serves `web/`; talks
                        to the manager only                                (lib + bin)
  chibioctl/            bin `chibioctl`: command line (manager only)       (bin)
  chibio-testkit/       tests only: scenarios, fault injection, invariant
                        checks, device fault campaign, `chibio-script-test` (lib + bins)
scripts/std/            the standard Rhai scripts (thermostat, chemostat, od,
                        turbidostat, zigzag, fluorescence,
                        legacy_control)
web/                    browser app (index.html, app/, vendor/), embedded
                        into chibio-web at build time
deploy/                 build.sh, deploy.sh, device-test.sh, fault-campaign.sh, env.sh;
                        systemd units chibiosq.service, chibiosq-web.service
                        (the package's) and chibiosq-dev.service,
                        chibiosq-web-dev.service (test deployments);
                        build-deb.sh and debian/ (the Debian package)
scripts/ci/             smoke test on the simulator, run by CI (.github/workflows/ci.yml)
.github/workflows/      ci.yml (clippy, armv7 check, tests, smoke test), release.yml (the
                        Debian package for a published release v*)
tests/fixtures/         legacy golden I2C traces and characterisation vectors
docs/                   design, hal, controlscripts, rpc-methods, usermanual,
                        openissues, todos, legacy-architecture,
                        FAULT-TEST-PLAN, debugging/, measurements/
```

## Toolchain

* Rust via rustup (stable; the workspace declares `rust-version = 1.85`, so
  the lock file resolves to crates that build with 1.85). Edition 2024.
* Cross-compiling: `rustup target add armv7-unknown-linux-musleabihf`,
  `cargo install cargo-zigbuild`, and zig (installed as a snap).
* `~/.cargo/bin` may not be on `PATH`; the deploy scripts add it.
* Every binary of the stack links `chibio-cq`, which makes mimalloc the
  global allocator (feature `mimalloc`, on by default;
  `--no-default-features` builds with the system allocator, as the device
  test `chibio-cq/tests/alloc_livelock.rs` needs). Real-time priorities
  are off unless the process has the permission; `CHIBIO_RT=off` turns them
  off explicitly (host runs of the stack as a normal user).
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

Dependencies: add a new third-party crate only to `[workspace.dependencies]`
in the root `Cargo.toml` (in a separate small commit, mentioned in your
report), and refer to it from your crate with `foo = { workspace = true }`.
Every crate has `[lints] workspace = true`.

## Building for the device

```sh
deploy/build.sh                 # all binaries, release, armv7 static musl
deploy/build.sh -p chibioctl    # one package
```
Output: `$CARGO_TARGET_DIR/armv7-unknown-linux-musleabihf/release/<bin>`
(default `target/`); the script prints the sizes of the binaries
`deploy.sh` copies (`CHIBIO_STACK_BINS` in `deploy/env.sh`: the stack, the
web, `chibioctl`, `chibio-hal-client`; about 38 MB).
`chibio-script-test` is not deployed: `chibioctl script test` is for the
development machine. `chibioctl --offline` runs `chibio-manager` next to
`chibioctl`, so both are deployed. Release
profile: `opt-level = "s"`, thin LTO, `panic = "unwind"` (native script
functions' panics must be catchable).

## Deploying

```sh
deploy/deploy.sh                       # build, then copy to chibio:/root/chibio/dev/<branch>/bin/
deploy/deploy.sh --no-build
deploy/deploy.sh --dest /root/chibio/bin   # the location the -dev units use
```
Environment overrides: `CHIBIO_HOST` (default `chibio`), `CHIBIO_DEVICE_DIR`
(default `/root/chibio/dev/<current branch>`). The script refuses
destinations outside `/root/chibio`, and binaries that are not stripped
armv7 release builds.

These are development deploys. Production installs use the Debian package
(below); with it installed, unit files of deploy/ copied to
`/etc/systemd/system/` override the package's units (remove them to go back
to the package).

## Debian package

One package, `chibiosq`, holds the whole stack for the device (Debian 10,
armhf): `deploy/build-deb.sh` builds the release binaries (as
`deploy/build.sh`, only the packaged crates) and packs them with
`dpkg-deb` (no debhelper, no source package; the control file and the
maintainer scripts are in `deploy/debian/`).

```sh
deploy/build-deb.sh                     # build, then target/deb/chibiosq_<version>_armhf.deb
deploy/build-deb.sh --no-build --out /tmp/deb
dpkg-deb -I target/deb/chibiosq_*.deb   # control file;  -c: the files
```
On the dev PC run the build inside the memory-capped scope like any build
(for example `deploy/build.sh -j 2 -p ...` first, then `--no-build`). Needs
`dpkg-deb` >= 1.19 and `file`. Everything is in `deploy/build-deb.sh`'s
header; in short:

* Version: `[workspace.package] version` of `Cargo.toml`; a semver
  pre-release becomes a Debian `~` version that sorts before the release
  (`0.9.0-alpha.1` -> `0.9.0~alpha.1`).
* Layout: `/usr/lib/chibiosq/` the supervisor, its children (it starts them
  from its own directory) and `chibio-web`; `/usr/lib/chibiosq/scripts/std/`
  the system script library; `/usr/bin/chibioctl` (it finds `chibio-manager`
  for `--offline` next to itself or in `../lib/chibiosq/`);
  `/lib/systemd/system/` the two units (deploy/'s as they are; not the -dev
  units); `/etc/default/chibiosq` (conffile);
  `/usr/share/doc/chibiosq/`. The user manual, section 8.2, has the table.
* Not packaged: `chibio-hal-client` (a development tool; `deploy.sh` still
  deploys it), `chibio-script-test`, the fault-campaign tools.
* Maintainer scripts: postinst creates `/var/lib/chibiosq`, enables and
  starts the units, and warns about unit files in `/etc/systemd/system/`; prerm stops the units on
  removal and before an upgrade (a running stack never mixes versions);
  purge removes the configuration but keeps `/var/lib/chibiosq`.
* xz compression (Debian 10's dpkg cannot read zstd, the default of
  Ubuntu's dpkg-deb); timestamps from `SOURCE_DATE_EPOCH` (default: the last
  commit).
* About 8 MB as a .deb, 34 MB installed.

**Releases** (`.github/workflows/release.yml`): publishing a GitHub release
whose tag is `v<version>` (exactly the workspace version, e.g.
`v0.9.0-alpha.1`; the workflow fails otherwise) builds the package from that
tag on an Ubuntu runner (cargo-zigbuild and zig from PyPI, the versions
pinned in the workflow), runs lintian (errors fail, warnings are shown) and
attaches the `.deb` to the release, with an install note in its text.
Releases with other tags (`base-<N>`) are ignored; a draft counts only once
it is published. Run it by hand (Actions, "Release", "Run workflow") to get
the package of a branch as a workflow artifact, without a release. The
tests run in `ci.yml`.

To release: bump the version in `Cargo.toml` on master, commit, then create
the release (a pre-release for a version with a pre-release part), e.g.
`git tag v<version> && git push origin v<version>` and
`gh release create v<version> --verify-tag [--prerelease] --notes "..."`, or
in the web interface.

## apt repository

`https://fgp.github.io/ChiBioSquared/debian/` (GitHub Pages, source "GitHub
Actions": no `gh-pages` branch; each deployment replaces the whole site).
The job `apt` of `.github/workflows/release.yml` rebuilds it after the job
`deb` of every published `v*` release (and when the workflow is run by
hand): it downloads the `.deb` of every published `v*` release and runs
`deploy/build-apt-repo.sh` (`apt-ftparchive`), which writes the suites
`stable` (versions without `~alpha`, `~beta`, `~rc`) and `testing` (all),
component `main`, architecture `armhf`, signed (`InRelease`, `Release.gpg`).
Deleting a release and running the workflow by hand removes its package.

* **The key**: ed25519, no expiry, fingerprint
  `D6FA6D0CC194AC9416BE39D10AF802CCD3A76978`. The public key is
  `deploy/apt/chibiosq-archive-keyring.gpg` (and `.asc`); the image installs
  it in `/usr/share/keyrings/` and `/etc/apt/sources.list.d/chibiosq.list`
  (suite `stable`). The secret key is only in the repository secret
  `APT_SIGNING_KEY` (armored, no passphrase); the job fails if the secret
  does not belong to the committed public key. A new key means a new public
  key in `deploy/apt/`, the secret replaced, and every installed device
  given the new keyring.
* **Settings**: Pages with build type "GitHub Actions"; the environment
  `github-pages` must allow deployments from tags `v*` (besides `master`).
* **Locally** (unsigned without a secret key in `GNUPGHOME`):
  `deploy/build-apt-repo.sh <dir with .debs> <out>`, needs `apt-utils` and
  `gpg` (e.g. in a `debian:bookworm` container).

## OS image

The OS image `chibiosq-os-<version>.img.xz` (an SD card image that flashes
the BeagleBone's eMMC; the user's view: [usermanual.md](usermanual.md), 8.5
and 8.6) is built in two stages:

1. **The base**, `chibiosq-base-<N>.img.xz` (`deploy/build-base.sh`):
   everything that does not depend on the package's version, made from the
   2021 Chi.Bio OS image (`ChiBio-OS-2021-06-18.img.xz`, BeagleBoard.org
   Debian 10 IoT, kernel 4.19.94-ti-r61, an eMMC flasher; from the Chi.Bio
   project's Dropbox, link and sha256 in the script). apt from archive.debian.org
   (BeagleBoard's repository off), kernel/boot/firmware packages held and
   every kernel package pinned out, the legacy software, web servers, IDE,
   Node.js, Python, compilers, rsyslog, Wi-Fi and Bluetooth, the BeagleBone
   AI's firmware and unused libraries and tools purged, files no package
   owns that nobody needs deleted, `apt-get full-upgrade` within buster,
   `sshfs`, host name `chibio`, the journal on flash with a cap
   (usermanual 8.3), `/etc/network/interfaces` only `lo` (enforced), then
   secrets and logs cleaned. Built rarely, when
   the script changes; `BASE_VERSION` (N) in the script is bumped then.
   Each base is published once as a release asset (release `base-<N>`) and
   recorded in `deploy/base-image.txt` (name, sha256, URL).
2. **The image** (`deploy/build-image.sh`): the recorded base plus the
   chibiosq `.deb`: the package installed with dpkg (it needs only systemd
   and init-system-helpers), the web UI on port 80, a DNS-SD record, the
   sources file `/usr/share/doc/chibiosq-os/SOURCES`, clean-up, trim, xz.
   No network apart from downloading the base, a few minutes.

The kernel is the 2021 image's 4.19.94-ti-r61, built by the Chi.Bio project
from <https://github.com/beagleboard/linux/tree/4.19.94-ti-r61> (per its forum
with the I2C timeout shortened; [kernel.md](kernel.md), docs/hal.md). It is not rebuilt here: both
stages check its sha256 and fail if `/boot` or `/lib/modules` change. The
headers of the scripts list every step.

```sh
# The base (rarely; needs the network):
deploy/build-base.sh --docker --out dist   # downloads the 2021 original (Dropbox; or --from FILE)
deploy/check-image.sh --docker --base dist/chibiosq-base-<N>.img.xz
# The image (downloads the base of deploy/base-image.txt into the work dir):
deploy/build-deb.sh --out dist
deploy/build-image.sh --docker --deb dist/chibiosq_*_armhf.deb --out dist
deploy/check-image.sh --docker dist/chibiosq-os-<version>.img.xz
```
* Both need Linux, root (loop devices, mount, chroot), and binfmt_misc for
  armhf (`qemu-user-static`; on a GitHub runner `docker/setup-qemu-action`),
  or `--docker` (runs them in a privileged `debian:bookworm` container; needs
  the docker group). `CHIBIO_IMAGE_DOCKER_ARGS` passes options to `docker
  run` (on the build machine: `"--cpuset-cpus 2-7,10-15 --memory 8g"`).
  Both scripts are self-contained (no shared library): the tag `base-<N>`
  holds only the `build-base.sh` that made base N.
* `build-image.sh --base FILE` uses a local copy of the base (its sha256
  must match `deploy/base-image.txt`; `--unrecorded-base` accepts another,
  to test a new base before publishing it).
* `--work DIR` (default `<out>/work`) holds the image while it is built
  (2.6 GB; deleted unless `--keep-work`), the downloaded base and an apt
  package cache; `--no-zero` skips trimming the free space (faster, bigger
  `.xz`).
* Outputs: the `.img.xz`, its `.sha256` and a `.manifest.txt` (for the base:
  the held, purged, upgraded and installed packages; both: the used space).
* Decided with the user (2026-12-18): from the lab's device only the capped
  persistent journal is taken over, not its time zone (UTC stays) or its
  `joe` editor; the default passwords of the 2021 image stay
  (usermanual 8.5). Removed: Wi-Fi and Bluetooth, the BeagleBone AI/DRA7
  packages, the libraries and tools listed in `PURGE_RE`, the boot scripts'
  git history, a cape's test video, the old kernel's initrd. Kept on
  purpose: `bind9-host` (avahi-daemon needs it, and it pulls in libicu),
  `perl` (i2c-tools), `gnupg` (apt keys), `screen`, `tmux`, `moreutils`,
  man pages and documentation. Compression: `xz -9e` (bzip2 -9 was 35 %
  bigger, gzip -9 48 %, zstd -19 --long about as big as xz -6).
* Times and sizes on the build machine (2026-12-18): the base about 11
  minutes (with the download of the original), 139 MB `.xz`, 434 MB used
  of the 2.3 GB root file system (the original: 1.9 GB used, 622 MB `.xz`);
  the image about 1.5 minutes, 144 MB `.xz`, 467 MB used. The check takes
  about 2 minutes.

Test without hardware: `deploy/check-image.sh [--docker] [--base] IMAGE`
mounts the result read-only and checks the units, the removed packages, the
kernel (only 4.19.94-ti-r61, its sha256, held, pinned), host name, journal,
DNS-SD record, network set-up, that no keys, logs or histories are left,
then (not with `--base`) runs `systemd-analyze verify` and the packaged stack
on the simulator in the armhf chroot (`chibioctl status`, the web UI
answering); one line per check, exit status 1 if one failed. Booting the
image needs a spare BeagleBone: it flashes the eMMC of the board it boots
on.

**Publishing a base** (by hand, once per N; the original's files, among them
the kernel, become public with it). The tag `base-<N>` points at a commit
without parents whose tree holds only the `build-base.sh` that made the base;
the release `base-<N>` holds the base:

```sh
blob=$(git hash-object -w deploy/build-base.sh)
commit=$(printf '100755 blob %s\tbuild-base.sh\n' "$blob" | git mktree \
  | xargs git commit-tree -m "build-base.sh of OS image base <N>")
git tag -a base-<N> -m "OS image base <N>" "$commit" && git push origin base-<N>
gh release create base-<N> --verify-tag --prerelease --latest=false \
  --title "OS image base <N>" --notes-file <notes> \
  dist/chibiosq-base-<N>.img.xz dist/chibiosq-base-<N>.img.xz.sha256 dist/chibiosq-base-<N>.manifest.txt
```
Then record its name, sha256 and URL in `deploy/base-image.txt` and commit.

**Release workflow**: the job `image` in `.github/workflows/release.yml` runs
after the job `deb`, only for a final release (a tag `v<version>` without
`-alpha`, `-beta` or `-rc`) that is the highest final version published (a
later fix of an older line, v1.0.1 after v1.1.0, gets no image; job
`newest`): `build-image.sh` on the job's package
(downloading the recorded base), the image attached to the release with a
note on the kernel's source in the release text. Then it deletes the image
from every other `v*` release (their `.deb` stays; their text gets a line
saying so): only the newest final release carries an image. Pre-releases get
the `.deb` only. The image (about 150 MB) is within GitHub's 2 GiB limit per
release asset.

## Running tests on the device

```sh
deploy/device-test.sh -p chibio-api                 # cross-build test binaries, copy, run
deploy/device-test.sh -p chibio-hal -- misrouted     # pass a filter to the test binaries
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
thermostat with its target set to 37 °C): the heater rules of the skill
and of docs/FAULT-TEST-PLAN.md §5 apply. Nothing in the harness caps the
target below the HAL's 70 °C cut-off; the 37 °C is the plan's rule.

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
`--sim-initial-od` (default 0), `--sim-doubling-time`, `--sim-nominal-latency`,
`--sim-watchdog-powers-reactors`. Logs go to journald when stderr is
the journal (a systemd service), else as text lines to stderr (see
"Reading the logs" below); the active safety limits are logged at start. The socket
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
`devices | health | info-hal | scan | info M0 | temps M0 | spectrum M0 --light
LASER650=0.5 | set M0 LEDA=0.1 --hold 2 | set M0 HEAT=0.3 --ttl 1 --hold 3 |
pump M0 P1 forward 1.5 | all-off M0 | all-off-everywhere | reprobe M2 |
reset-fault M0 | stress --secs 300 M0 M2`.
A device is a slot name or a device ID. The client itself enforces the
CLAUDE.md test limits (heater ≤ 0.3 duty and
≤ 1 s TTL; stirrer, LEDs, laser ≤ 0.5; pumps ≤ 2 s; no UV). It has no
temperature limit of its own: the HAL's cut-off is the only one.

Tests: `cargo test -p chibio-hal --test server_sim` starts the binary and the
in-process server on the simulator.

## Running the full stack (`chibio-supervisor`, `chibioctl`)

The supervisor is the main process ([design.md](design.md),
"Supervisor"): it spawns, in this order, `chibio-hal`, `chibio-datalogger`,
one `chibio-reactor --device <id>` per present device and `chibio-manager`,
from `--bin-dir` (default: its own directory), and serves its method table
on the command queue (`<socket-dir>/control.sock`, `control.ext.sock` for
the manager). The outside clients (`chibio-web`, `chibioctl`) talk only to
the manager, on `control.json.sock`, `hal.json.sock` and
`reactors.json.sock`.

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
Options: `--backend real|sim`, `--hal-config <hal.toml>`, `--socket-dir`
(else `$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`), `--data-dir` (env
`CHIBIO_DATA_DIR`, default `/var/lib/chibiosq`),
`--bin-dir`, `--script-dir` (the user's script library, listed and copied
into each new experiment; default `<data-dir>/scripts`), `--system-script-dir`
(env `CHIBIO_SYSTEM_SCRIPT_DIR`; the shipped scripts, searched first, copied
with it; default none), `--ntp-flag` (default
`/run/systemd/timesync/synchronized`), `--no-timedatectl`,
`--no-set-system-clock` (tests without `CAP_SYS_TIME`), `--rescan-interval`
(60 s), `--ping-interval` (5 s),
`--max-poll-failures` (6; the real-time children, the HAL and the
reactors), `--nonrt-liveness-timeout` (60 s; the datalogger and the
manager), `--leftover-wait` (45 s), `--hal-ready-timeout` (120 s),
`--reactor-ready-timeout` (600 s), `--max-backoff` (60 s), and the sim options of
`chibio-hal` (`--sim-reactors`, `--sim-seed`, `--sim-initial-temp`,
`--sim-initial-od`, `--sim-doubling-time`, `--sim-nominal-latency`,
`--sim-watchdog-powers-reactors`).

The datalogger and the manager take the same `--socket-dir` and data root
(`--data-root`, env `CHIBIO_DATA_DIR`); the supervisor passes both. The
datalogger commits every `--commit-interval` seconds (env
`CHIBIO_COMMIT_INTERVAL`, default 60). On the device the units read these
from `/etc/default/chibiosq`.

On a machine where systemd does not report the clock as NTP-synchronised
(macOS, containers) the clock stays `Unconfirmed` and `experiment create` is
refused. Pass `--ntp-flag <an existing file>` to treat the clock as
synchronised (as `scripts/ci/sim-smoke.sh` does). `time confirm` and
`experiment create --confirm-time` set the system clock, which needs root
unless the supervisor runs with `--no-set-system-clock`.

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
  fails `max-poll-failures` polls in a row is killed and respawned (the
  non-real-time datalogger and manager: when they exit, or answer no `ping`
  for `nonrt-liveness-timeout`). A HAL
  restart leaves the reactor processes running (they pause and re-apply their
  outputs).
* **Children die with the supervisor:** each child gets the read end of the
  supervisor's pipe as fd 3 (`--parent-pipe 3`) and shuts down as on
  SIGTERM when it sees its end of file. A new supervisor ends whatever an
  earlier one left behind (the HAL by its socket, the datalogger and the
  reactors by their lock files) and starts every process afresh. The
  systemd unit (`deploy/chibiosq.service`) uses `KillMode=mixed` (SIGTERM
  to the supervisor, which stops its children itself in the reverse start
  order; SIGKILL to what is left after the stop timeout).
* **The starvation watchdog** (design.md 11.7) runs in every supervisor:
  if its real-time threads get no CPU for 25–35 s, it reboots the board
  (as root). The board's hardware watchdog is armed only with
  `--watchdog-device /dev/watchdog0`, which `chibiosq.service` passes;
  such a supervisor killed with SIGKILL leaves it armed, and the board
  resets 60 s later unless systemd's restart pets it again. Don't pass it
  to a supervisor started by hand or by a test.
* **SIGTERM/SIGINT:** the manager gets SIGTERM first (10 s), then the
  reactors (each owner sends its last values, runs resume later; 45 s,
  then SIGKILL), then the datalogger (writes what still arrives,
  clean-stop mark; 40 s), then the HAL (all-off, watchdog stop; 30 s),
  then the control socket is removed; exit 0.
* **Experiments** are the manager's: `create_experiment` (with its
  members), `add_device`, `end_experiment`, `delete_experiment`, `experiments`, … on
  its control service; the manager joins, resumes and stops the reactors.
  The supervisor keeps the clock trust and the processes; the datalogger
  writes the data and runs the periodic WAL checkpoint (every 15 min).
* **Clock trust** (`time_status`, asked by the manager at an experiment's
  creation and at a resume after a reboot):
  `Synced` from the NTP flag file or `timedatectl show -p NTPSynchronized`,
  unless the wall clock is before the newest checkpoint; `confirm_time` sets
  the system clock (`clock_settime`) only while `Unconfirmed` and is kept in
  `state/time_confirmation.json` for the rest of the boot (kernel boot ID).
  Once trusted, the state stays trusted; wall-clock steps are logged, and an
  NTP correction after a user confirmation is logged as `clock_discrepancy`.

`chibioctl` (any machine with access to the socket directory; `--socket-dir`,
default `/run/chibio`; `--json`):

```
chibioctl status | rescan
chibioctl state [<dev>] [--prefix P] | watch [<dev>...] [--prefix P] [--once]   # watch = a loop of watch_next
chibioctl time status | time confirm <epoch-ms|YYYY-MM-DDTHH:MM:SSZ>
chibioctl experiment create <name> [--confirm-time T] | current | list | end | state [--experiment F]
chibioctl experiment notes [TEXT | --file F | --clear] [--experiment F]
chibioctl experiment history <dev> --names A,B [--from S] [--to S] [--max-points N] [--experiment F]
chibioctl experiment name <dev> <name> | name <dev> --clear
chibioctl reactor <dev> status | vars [--all] [--prefix P] | set <var> <value> [--hold] [--session ID] | release <session> <res>
chibioctl reactor <dev> join [--std] [--script NAME=std/x.rhai]... [--config run.json]
chibioctl reactor <dev> activate <script> | deactivate <script> | all-off
chibioctl reactor <dev> records [--experiment F] [--after N] [--limit N] [--tail] [--follow] [--newest] [--before SEQ] [--kind K]... [--event E]... [--source S]...
chibioctl reactor <dev> history --names A,B [--from S] [--to S] [--max-points N] [--experiment F]
chibioctl reactor <dev> measure temps|od [N] | restart
chibioctl export <PATH|-> [--experiment F] [--device D] | db query <sql> [--param JSON]... [--experiment F]
chibioctl --offline [--data-dir ROOT] export | db query | exp list | exp state | exp history | reactor <id> records|history
chibioctl hal devices | health | hal-info | scan | info <dev> | temps <dev> | reprobe <slot> | all-off <dev>
chibioctl hal reset-fault <dev> | reset-heater-lock <dev>
chibioctl sim inoculate <dev> <od> | sim snapshot <dev>                  # simulator HAL only
chibioctl fault inject <bus|M0|device:ID> <kind...> [--start-after D] [--duration D] [--burst ON/OFF] [--probability P] [--count N]
chibioctl fault inject --json-spec '<FaultSpec JSON>' | fault clear [id] | fault list   # simulator HAL only
chibioctl script test <file.rhai> --sim 30m [--with-std] [--lib std/fluorescence.rhai] [--init VAR=VALUE] [--temp 25]
```
`experiment` can be abbreviated `exp`. The complete command reference is in
[usermanual.md](usermanual.md), "chibioctl".
`<dev>` is a slot (`M0`), a device ID or a readable name. `script test` runs
`chibio-script-test` (chibio-testkit, next to `chibioctl`): the whole reactor
runtime on an in-process simulator and virtual clock (hours in seconds); it
exits 1 if a run failed. `--offline` runs `chibio-manager --offline <command> <JSON args>` (next
to `chibioctl`) on the data root (`--data-dir`, env `CHIBIO_DATA_DIR`);
refused while the stack runs.

`watch` and the web's live stream are loops over the manager's long poll
`watch_next(cursor, filters, max_wait)`: it returns the items after the
cursor (state changes, records, history rows, the system state; at most 1000
and at most 10 s of waiting), or an answer that starts the client over (a
`Reset`) when the manager's window has moved on. A fresh cursor continues
after the last `history` page the client has. See [controlscripts.md](controlscripts.md),
"Testing a script".

A complete example run (standard scripts, calibration, export) is in
[usermanual.md](usermanual.md), "A complete example".

Tests: `cargo test -p chibio-supervisor --test full_stack` runs the real
binaries on the simulator (kill -9 of a reactor, the HAL and the supervisor;
a restart without a gap in the records; the manager restarted; end and CSV
export; clock trust and pointer repair; a spinning script throttled). The
command queue's own tests are in `crates/chibio-cq/tests`; the stack tests
with fault injection in `crates/chibio-testkit/tests` (the long ones are
`#[ignore]`).

## Running the web service (`chibio-web`)

The supervisor does not start it; it talks only to the manager. With a
stack running (see above):

```sh
target/debug/chibio-web --socket-dir /tmp/chibio     # then open http://localhost:5000
target/debug/chibio-web --socket-dir /tmp/chibio --web-root web   # serve web/ from disk: edit and reload
```
Options: `--listen` (else `$CHIBIO_LISTEN`, else `0.0.0.0:5000`),
`--socket-dir` (else `$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`), `--web-root`
(serve the frontend from this directory instead of the copy embedded at
build time); log filter in `RUST_LOG`.

## Reading the logs

The stack's processes log through `chibio_cq::logging` (docs/design.md,
"Logging"). Under systemd (stderr is the journal) every record goes to
journald with its fields, so filter by field:

```
journalctl -u chibiosq                                  # the whole stack
journalctl -u chibiosq SYSLOG_IDENTIFIER=chibio-hal     # one process
journalctl -u chibiosq DEVICE=<id>                      # one reactor process
journalctl -u chibiosq SCRIPT=thermostat DEVICE=<id>    # one script there
journalctl -u chibiosq TARGET=script_failure            # failed script runs
journalctl -u chibiosq TARGET=script -p warning         # scripts' log_warn / log_error
journalctl -u chibiosq -o verbose                       # all fields of each record
```

Scripts' log lines and failed runs are in the journal only (no records
in the experiment's data). Started by hand or by a test (no journal),
the processes write text lines to stderr instead, with the fields in
braces:

```
2026-12-17T10:00:00.123456Z  WARN chibio-reactor script_failure{device=M0 script=od handler=tick error=boom line=3 column=5}: handler failed: boom (line 3, column 5)
```

The testkit's process stacks keep these in their log files
(`logs/<scenario>/supervisor-<n>.log`; the testkit reads them back with
`chibio_cq::logging::parse_text`).

## Inspecting experiment data

Each experiment is one SQLite database,
`<data-dir>/experiments/<folder>/experiment.sqlite` (layout and tables:
[design.md](design.md), "Experiments and data"; the schema is in
`crates/chibio-datalogger/src/db/schema.rs`). It can
be read while the experiment runs, with any SQLite tool of **version 3.37
or newer** (the tables are `STRICT`; older versions refuse the schema as
malformed; Debian 10's Python has 3.27). Two rules:
* **Open it read-only** (`sqlite3 -readonly`, `?mode=ro` in a URI, or
  `sqlite3.connect("file:…?mode=ro", uri=True)` in Python). Only the
  datalogger and the manager write; a manual write can break the
  invariants they rely on (contiguous `seq`, the consistent stored state).
  `chibioctl db query` is the read-write expert interface, without
  safeguards.
* **Keep transactions short** and close the connection when done. An open
  read transaction (an unfinished query, a notebook holding a cursor, a
  `BEGIN` without `COMMIT`) keeps the WAL from being reset, so
  `experiment.sqlite-wal` grows until it is closed.

```sh
sqlite3 -readonly experiments/<folder>/experiment.sqlite \
  "SELECT dev, device_id, name, joined_at FROM devices;"
# The `samples` view: one row per value change, readable reactor name,
# experiment time `t_exp` and real time `t_real` (epoch ms, from the
# experiment's time base; as in the CSV export):
sqlite3 -readonly -header -csv experiments/<folder>/experiment.sqlite \
  "SELECT * FROM samples WHERE variable = 'od.value' ORDER BY device_id, seq;" > od.csv
# Events:
sqlite3 -readonly experiments/<folder>/experiment.sqlite \
  "SELECT dev, seq, t_exp, source, event, data FROM records WHERE event IS NOT NULL;"
```
```python
import sqlite3, pandas as pd
con = sqlite3.connect("file:experiment.sqlite?mode=ro", uri=True)
df = pd.read_sql("SELECT * FROM samples", con)
con.close()
```
The device has no `sqlite3` binary. A plain file copy of a database in use
can be inconsistent: copy it after the experiment ended (the WAL is then
empty and only `experiment.sqlite` matters), or use `chibioctl export` (the zip, or one
reactor's CSV) while it runs.

## Device directories

| Path | Use |
|---|---|
| `/root/chibio/dev/<branch>/bin/`, `…/tests/` | your binaries and test binaries |
| `/root/chibio/dev/<branch>/…` | experiments/state of your test runs (pass explicit paths) |
| `/tmp/chibio/` | development socket directory (`CHIBIO_SOCKET_DIR`) |
| `/tmp/chibio-hw.lock` | the hardware lock |
| `/root/chibio/bin/` | the binaries of the -dev units (`chibiosq-dev.service`, `chibiosq-web-dev.service`) |
| `/root/chibio/data/` | the -dev units' data directory: test data only |
| `/root/chibio/scripts/` (with `std/`) | the -dev units' system script library |
| `/etc/default/chibiosq-dev` | the -dev units' configuration |
| `/var/lib/chibiosq/` | the real experiments, of the package's units: never touched by tests |
| `/usr/lib/chibiosq/`, `/etc/default/chibiosq` | the package's binaries, scripts and configuration |

Test deployments go to `/root/chibio` (`deploy/deploy.sh --dest
/root/chibio/bin`) and run under the -dev units, installed by hand in
`/etc/systemd/system/` from `deploy/`. They conflict with the package's units
and the legacy service: starting one stops the other.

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
