# shellcheck shell=bash
# Common environment for the deploy scripts (sourced, not executed).
#
# * cargo-zigbuild lives in ~/.cargo/bin, which may not be on PATH.
# * When zig is the snap (the dev PC), its lib directory is read-only;
#   cargo-zigbuild needs a writable copy (shared by all worktrees) in
#   ~/.cache/chibio/zig-lib. Any other zig (CI: `pip install cargo-zigbuild
#   ziglang`) is used as it is, unless ZIG_LIB_DIR is set.

export PATH="$HOME/.cargo/bin:$PATH"
export CHIBIO_TARGET="${CHIBIO_TARGET:-armv7-unknown-linux-musleabihf}"

if [ -z "${ZIG_LIB_DIR:-}" ] && [ -d /snap/zig/current/lib ]; then
    export ZIG_LIB_DIR="$HOME/.cache/chibio/zig-lib"
    if [ ! -d "$ZIG_LIB_DIR" ]; then
        echo "creating writable zig lib copy in $ZIG_LIB_DIR (~185 MB)" >&2
        mkdir -p "$(dirname "$ZIG_LIB_DIR")"
        cp -r /snap/zig/current/lib "$ZIG_LIB_DIR.partial"
        mv "$ZIG_LIB_DIR.partial" "$ZIG_LIB_DIR"
    fi
fi

# The binaries deployed to the device: the stack (the supervisor starts the
# HAL, the datalogger, the reactors and the manager from its own directory),
# the web, chibioctl (its --offline mode runs chibio-manager next to it) and
# the HAL's diagnosis tools. Not chibio-script-test (`chibioctl script
# test`): a development tool, too big for the device's disk.
# The Debian package (build-deb.sh) has its own list, CHIBIO_DEB_LIB_BINS
# and CHIBIO_DEB_USER_BINS: without the HAL's diagnosis tools.
# shellcheck disable=SC2034  # used by the scripts that source this file
CHIBIO_STACK_BINS=(chibio-supervisor chibio-hal chibio-datalogger chibio-reactor chibio-manager
    chibio-web chibioctl chibio-hal-client chibio-hal-diag)
# The Debian package: the programs systemd and the supervisor start, in
# /usr/lib/chibiosq/ (the supervisor starts its children from its own
# directory), and the user's commands, in /usr/bin/ (chibioctl finds
# chibio-manager in ../lib/chibiosq/). The cargo packages that build them:
# CHIBIO_DEB_CRATES.
# shellcheck disable=SC2034
CHIBIO_DEB_LIB_BINS=(chibio-supervisor chibio-hal chibio-datalogger chibio-reactor chibio-manager chibio-web)
# shellcheck disable=SC2034
CHIBIO_DEB_USER_BINS=(chibioctl)
# shellcheck disable=SC2034
CHIBIO_DEB_CRATES=(chibio-supervisor chibio-hal chibio-datalogger chibio-control chibio-manager chibio-web chibioctl)

# Repository root (the directory containing this script's parent).
CHIBIO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export CHIBIO_ROOT

# Device defaults: host alias and the per-branch directory under /root/chibio/dev.
export CHIBIO_HOST="${CHIBIO_HOST:-chibio}"
chibio_branch() {
    git -C "$CHIBIO_ROOT" rev-parse --abbrev-ref HEAD
}
export CHIBIO_DEVICE_DIR="${CHIBIO_DEVICE_DIR:-/root/chibio/dev/$(chibio_branch)}"
