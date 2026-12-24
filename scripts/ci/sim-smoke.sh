#!/usr/bin/env bash
# Quick end-to-end smoke test on the simulated HAL (no hardware, no lock).
# Starts the supervisor (with it the HAL, the datalogger, the manager and the
# reactor of M0), creates an experiment, joins M0 with
# the standard scripts, activates the thermostat, checks that variables update
# and records appear, then ends the experiment and exports it.
# Usage: scripts/ci/sim-smoke.sh [BIN_DIR]   (default: target/debug; build first)
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${1:-$ROOT/target/debug}
WORK=$(mktemp -d /tmp/chibio-smoke.XXXXXX)   # sockets must be short paths
SOCK=$WORK/s DATA=$WORK/d
mkdir -p "$SOCK" "$DATA"
SUP_PID=

fail() { echo "SMOKE FAIL: $*" >&2; echo "--- supervisor log ---" >&2; tail -n 60 "$WORK/sup.log" >&2 || true; exit 1; }
cleanup() {
    if [ -n "$SUP_PID" ] && kill -0 "$SUP_PID" 2>/dev/null; then
        kill -TERM "$SUP_PID" 2>/dev/null || true
        for _ in $(seq 1 100); do kill -0 "$SUP_PID" 2>/dev/null || break; sleep 0.2; done
        kill -KILL -- "-$SUP_PID" 2>/dev/null || kill -KILL "$SUP_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

ctl() { timeout 30 "$BIN/chibioctl" --socket-dir "$SOCK" "$@"; }
step() { echo "== $*"; }

# Poll a command until it succeeds (max SECS seconds).
wait_for() {
    local secs=$1 what=$2; shift 2
    for _ in $(seq 1 $((secs * 5))); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done
    fail "timeout waiting for: $what"
}

step "start supervisor on the simulator"
setsid "$BIN/chibio-supervisor" --backend sim --sim-reactors M0 --sim-initial-temp 25 \
    --socket-dir "$SOCK" --data-dir "$DATA" --script-dir "$ROOT/scripts" \
    --ntp-flag "$WORK/ntp" --no-timedatectl --no-set-system-clock \
    >"$WORK/sup.log" 2>&1 &
SUP_PID=$!
touch "$WORK/ntp"    # pretend the clock is NTP-synchronised
wait_for 60 "supervisor control socket" test -S "$SOCK/control.sock"
wait_for 60 "reactor M0 to appear" bash -c "'$BIN/chibioctl' --socket-dir '$SOCK' status | grep -q 'M0 .*running'"

step "experiment + join with the standard scripts"
ctl experiment create "ci smoke" || fail "create experiment"
ctl reactor M0 join --std || fail "join --std"
# The manager joins it in the background.
wait_for 60 "M0 to run" bash -c "'$BIN/chibioctl' --socket-dir '$SOCK' reactor M0 status | grep -q 'running in'"

step "thermostat to 30 C"
ctl reactor M0 set thermostat.target 30 || fail "set target"
ctl reactor M0 activate thermostat || fail "activate thermostat"

step "variables update"
vars() { ctl reactor M0 vars --all; }
now=$(vars)
grep -q 'thermostat.target' <<<"$now" || fail "thermostat.target not among the variables"
# The live view is fed through the datalogger: the adapters thread reports
# the heater after its next HAL step, so allow a few seconds.
heats=
for _ in $(seq 1 30); do
    grep -Eq '^hw\.heater\.duty +[0-9.]*[1-9]' <<<"$(vars)" && { heats=1; break; }
    sleep 0.5
done
[ -n "$heats" ] || fail "thermostat does not drive the heater within 15 s (hw.heater.duty is 0)"
# The reactor samples the temperatures every few seconds: wait for a change.
temps() { vars | grep -E '^hw\.temp\.(internal|external|ir) '; }
t0=$(temps)
changed=
for _ in $(seq 1 60); do
    sleep 0.5
    [ "$(temps)" = "$t0" ] || { changed=1; break; }
done
[ -n "$changed" ] || fail "temperature variables did not change within 30 s"

step "records appear"
recs=$(ctl reactor M0 records --tail --limit 50) || fail "records"
grep -q 'sample' <<<"$recs" || fail "no sample records"
grep -q 'script_activated' <<<"$recs" || fail "no script_activated event"

step "end experiment and export"
ctl reactor M0 deactivate thermostat || fail "deactivate"
ctl experiment end || fail "end experiment"
ctl export "$WORK/data.zip" || fail "export"
grep -aq '\.csv' "$WORK/data.zip" || fail "no CSV file in the exported zip"
ctl export --device M0 - >"$WORK/m0.csv" || fail "export --device M0"
head -n 1 "$WORK/m0.csv" | grep -q '^reactor,device_id,seq,' || fail "no CSV header"
[ "$(wc -l <"$WORK/m0.csv")" -gt 1 ] || fail "no CSV rows"
ctl --offline --data-dir "$DATA" export "$WORK/x.zip" >/dev/null 2>&1 && fail "offline export while the stack runs"

step "stop supervisor"
kill -TERM "$SUP_PID"
for _ in $(seq 1 100); do kill -0 "$SUP_PID" 2>/dev/null || break; sleep 0.2; done
! kill -0 "$SUP_PID" 2>/dev/null || fail "supervisor did not exit on SIGTERM"
wait "$SUP_PID" || fail "supervisor exit status $?"
SUP_PID=

step "offline reads"
ctl --offline --data-dir "$DATA" experiment list | grep -q 'ci smoke' || fail "offline experiment list"
ctl --offline --data-dir "$DATA" export "$WORK/offline.zip" || fail "offline export"
grep -aq '\.csv' "$WORK/offline.zip" || fail "no CSV file in the offline zip"
echo "SMOKE OK"
