#!/usr/bin/env bash
# Cross-builds test binaries, copies them to the device and runs them there.
#
#   deploy/device-test.sh [cargo args...] [-- test-binary args...]
#   e.g.  deploy/device-test.sh -p chibio-api
#         deploy/device-test.sh -p chibio-hal -- --test-threads=1 misrouted
#
# Binaries go to $CHIBIO_DEVICE_DIR/tests/ (default
# /root/chibio/dev/<branch>/tests/). Tests that touch I2C/GPIO must take the
# hardware lock themselves or be run under `flock /tmp/chibio-hw.lock`
# (CLAUDE.md); set CHIBIO_TEST_WRAP="flock -w 600 /tmp/chibio-hw.lock" to wrap
# every binary. Exit status: non-zero if any test binary failed.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
cd "$CHIBIO_ROOT"

cargo_args=()
test_args=()
while [ $# -gt 0 ]; do
    if [ "$1" = "--" ]; then shift; test_args=("$@"); break; fi
    cargo_args+=("$1"); shift
done

# All tests, unless the arguments select some. Without debug symbols: with
# them a test binary has more than 100 MB, too much for the device's disk.
which=(--tests)
for a in "${cargo_args[@]}"; do
    case "$a" in --test | --test=*) which=() ;; esac
done
export CARGO_PROFILE_DEV_STRIP=debuginfo
json="$(cargo zigbuild "${which[@]}" --target "$CHIBIO_TARGET" --message-format=json "${cargo_args[@]}")"
mapfile -t exes < <(printf '%s\n' "$json" | grep '"test":true},"features"' | grep -o '"executable":"[^"]*"' | sed 's/"executable":"\(.*\)"/\1/' | sort -u)
[ ${#exes[@]} -gt 0 ] || { echo "no test binaries built" >&2; exit 1; }

dest="$CHIBIO_DEVICE_DIR/tests"
case "$dest" in /root/chibio/*) ;; *) echo "refusing to use $dest" >&2; exit 2 ;; esac
ssh "$CHIBIO_HOST" "mkdir -p '$dest'"

wrap="${CHIBIO_TEST_WRAP:-}"
status=0
for e in "${exes[@]}"; do
    name="$(basename "$e")"
    echo "=== $name (on $CHIBIO_HOST)"
    scp -q "$e" "$CHIBIO_HOST:$dest/"
    # shellcheck disable=SC2029  # expand locally on purpose
    ssh "$CHIBIO_HOST" "cd '$dest' && $wrap './$name' ${test_args[*]:-}" || status=1
    # The device has little disk space.
    ssh "$CHIBIO_HOST" "rm -f '$dest/$name'" 2>/dev/null
done
exit $status
