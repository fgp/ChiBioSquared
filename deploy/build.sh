#!/usr/bin/env bash
# Cross-builds the release binaries for the device (armv7, static musl).
#
#   deploy/build.sh [extra cargo args...]      e.g. deploy/build.sh -p chibioctl
#
# Output: $CARGO_TARGET_DIR (default target)/armv7-unknown-linux-musleabihf/release/<binary>.
# Prints the sizes of the binaries deploy.sh copies (CHIBIO_STACK_BINS in env.sh).
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
cd "$CHIBIO_ROOT"

cargo zigbuild --release --target "$CHIBIO_TARGET" --bins "$@"

out="${CARGO_TARGET_DIR:-target}/$CHIBIO_TARGET/release"
total=0
for b in "${CHIBIO_STACK_BINS[@]}"; do
    [ -f "$out/$b" ] || continue
    s=$(stat -c %s "$out/$b")
    total=$((total + s))
    printf '%9d  %s\n' "$s" "$out/$b"
done
printf '%9d  total\n' "$total"
