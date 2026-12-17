#!/usr/bin/env bash
# Builds (unless --no-build) and copies the release binaries to the device:
# the stack, the web, chibioctl and the HAL tools (CHIBIO_STACK_BINS in
# env.sh), from $CARGO_TARGET_DIR (default target).
#
#   deploy/deploy.sh [--no-build] [--dest DIR] [--host HOST]
#
# Default destination: $CHIBIO_HOST:$CHIBIO_DEVICE_DIR/bin/, i.e.
# chibio:/root/chibio/dev/<current-branch>/bin/. Only ever deploy into
# /root/chibio (CLAUDE.md); the units of deploy/, installed by hand in
# /etc/systemd/system/, use /root/chibio/bin/. Production installs use the
# Debian package instead (deploy/build-deb.sh; binaries in /usr/lib/chibiosq/).
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
cd "$CHIBIO_ROOT"

build=1
dest="$CHIBIO_DEVICE_DIR/bin"
host="$CHIBIO_HOST"
while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) build=0 ;;
        --dest) dest="$2"; shift ;;
        --host) host="$2"; shift ;;
        *) echo "usage: $0 [--no-build] [--dest DIR] [--host HOST]" >&2; exit 2 ;;
    esac
    shift
done

case "$dest" in
    /root/chibio/*) ;;
    *) echo "refusing to deploy outside /root/chibio: $dest" >&2; exit 2 ;;
esac

[ "$build" = 1 ] && deploy/build.sh

# Only the release build for the device: never a debug build, a host build
# or a binary with debug info.
out="${CARGO_TARGET_DIR:-target}/$CHIBIO_TARGET/release"
files=()
for b in "${CHIBIO_STACK_BINS[@]}"; do
    [ -f "$out/$b" ] || continue
    desc="$(file -b "$out/$b")"
    case "$desc" in
        *ARM*", stripped"*) ;;
        *) echo "not a stripped armv7 binary: $out/$b ($desc)" >&2; exit 1 ;;
    esac
    files+=("$out/$b")
done
# The supervisor spawns the HAL, the datalogger, the reactors and the
# manager from its own directory: they must be deployed with it (a partial
# build, e.g. -p chibioctl, deploys only what exists).
for c in chibio-hal chibio-datalogger chibio-reactor chibio-manager; do
    if [ -f "$out/chibio-supervisor" ] && [ ! -f "$out/$c" ]; then
        echo "chibio-supervisor without $c in $out; build it (deploy/build.sh)" >&2
        exit 1
    fi
done
[ ${#files[@]} -gt 0 ] || { echo "no binaries in $out; build first" >&2; exit 1; }

ssh "$host" "mkdir -p '$dest'"
scp -q "${files[@]}" "$host:$dest/"
echo "deployed ${#files[@]} binaries to $host:$dest/"
