#!/usr/bin/env bash
# Cross-builds the release binaries for the device (armv7, static musl).
#
#   deploy/build.sh [extra cargo args...]      e.g. deploy/build.sh -p chibioctl
#
# Output: target/armv7-unknown-linux-musleabihf/release/<binary>
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
cd "$CHIBIO_ROOT"

cargo zigbuild --release --target "$CHIBIO_TARGET" --bins "$@"

out="${CARGO_TARGET_DIR:-target}/$CHIBIO_TARGET/release"
for b in chibio-hal chibio-hal-client chibio-hal-diag chibio-reactor chibio-supervisor chibio-datalogger chibio-manager chibio-web chibioctl; do
    [ -f "$out/$b" ] && ls -l "$out/$b"
done
