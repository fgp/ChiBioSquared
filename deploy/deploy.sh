#!/usr/bin/env bash
# Builds (unless --no-build) and copies the release binaries to the device.
#
#   deploy/deploy.sh [--no-build] [--dest DIR] [--host HOST]
#
# Default destination: $CHIBIO_HOST:$CHIBIO_DEVICE_DIR/bin/, i.e.
# chibio:/root/chibio/dev/<current-branch>/bin/. Only ever deploy into
# /root/chibio (CLAUDE.md); the systemd units use /root/chibio/bin/.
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

out="target/$CHIBIO_TARGET/release"
files=()
for b in chibio-hal chibio-hal-client chibio-hal-diag chibio-reactor chibio-supervisor chibio-datalogger chibio-web chibioctl; do
    [ -f "$out/$b" ] && files+=("$out/$b")
done
# The supervisor spawns the datalogger from its own directory: it must be
# deployed with it (a partial build, e.g. -p chibioctl, deploys only what exists).
if [ -f "$out/chibio-supervisor" ] && [ ! -f "$out/chibio-datalogger" ]; then
    echo "chibio-supervisor without chibio-datalogger in $out; build it (deploy/build.sh)" >&2
    exit 1
fi
[ ${#files[@]} -gt 0 ] || { echo "no binaries in $out; build first" >&2; exit 1; }

ssh "$host" "mkdir -p '$dest'"
scp -q "${files[@]}" "$host:$dest/"
echo "deployed ${#files[@]} binaries to $host:$dest/"
