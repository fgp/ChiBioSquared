#!/bin/bash
# Exercises deploy/upgrade-during-experiment.sh end to end on the simulated
# HAL, with no hardware: it builds a fake installation (bin/, scripts/,
# data/) from an OLD build, runs an experiment in it, and then upgrades that
# installation to a NEW build while the experiment is open.
#
# Usage:
#   upgrade-during-experiment-test.sh OLD_BIN NEW_BIN OLD_LIB NEW_LIB [OLD_VER NEW_VER]
#     OLD_BIN  directory with the old binaries (target/debug of the old tree,
#              or the binaries copied off the device)
#     NEW_BIN  the same for the new tree
#     OLD_LIB  the old system script library (the dir that holds std/)
#     NEW_LIB  the same for the new tree
#     OLD_VER  the version string the old chibioctl prints (default 0.9.0-alpha.1)
#     NEW_VER  the same for the new one (default 0.9.0-alpha.2)
#
# Two scenarios:
#   A  a real upgrade: it must succeed, and the experiment must resume with
#      the same active scripts, a later t_exp, the new scripts in its copy
#      and a database that agrees with them
#   B  a failing upgrade (the new supervisor refuses to start): it must roll
#      back to the old binaries and the old scripts, restore the experiment
#      folder from the copy, keep the backup, and bring the old stack back
#      with the experiment resumed
set -uo pipefail

OLD_BIN=${1:?OLD_BIN} NEW_BIN=${2:?NEW_BIN} OLD_LIB=${3:?OLD_LIB} NEW_LIB=${4:?NEW_LIB}
OLD_VER=${5:-0.9.0-alpha.1} NEW_VER=${6:-0.9.0-alpha.2}
HERE=$(cd "$(dirname "$0")" && pwd)
UPGRADE=$HERE/upgrade-during-experiment.sh
[ -x "$UPGRADE" ] || { echo "no $UPGRADE"; exit 2; }

NEEDED="chibio-supervisor chibio-hal chibio-datalogger chibio-reactor chibio-manager chibio-web chibioctl"

PASS=0 FAIL=0
ok()   { echo "   ok   $*"; PASS=$((PASS+1)); }
bad()  { echo "   FAIL $*"; FAIL=$((FAIL+1)); }
note() { echo "   --   $*"; }
check(){ if [ "$2" = "$3" ]; then ok "$1 ($2)"; else bad "$1: expected '$3', got '$2'"; fi; }

W=
teardown() {
    [ -n "${W:-}" ] || return 0
    [ -x "$W/stackctl" ] && "$W/stackctl" stop >/dev/null 2>&1
    rm -rf "$W"; W=
}
trap teardown EXIT

# A fake installation plus a running experiment on the old build.
setup() {
    teardown
    W=$(mktemp -d /tmp/upgtest.XXXXXX)       # sockets need a short path
    R=$W/root; SOCK=$W/s
    mkdir -p "$R/bin" "$R/data" "$SOCK"
    for b in $NEEDED; do
        [ -x "$OLD_BIN/$b" ] || { echo "no $OLD_BIN/$b"; return 1; }
        cp -a "$OLD_BIN/$b" "$R/bin/"
    done
    cp -a "$OLD_LIB" "$R/scripts"
    touch "$W/ntp"

    cat > "$W/stackctl" <<EOF
#!/bin/bash
R=$R; SOCK=$SOCK; W=$W
case "\$1" in
  start)
    setsid "\$R/bin/chibio-supervisor" --backend sim --sim-reactors M0,M3 --sim-initial-temp 25 \\
        --socket-dir "\$SOCK" --data-dir "\$R/data" --script-dir "\$R/scripts" \\
        --ntp-flag "\$W/ntp" --no-timedatectl --no-set-system-clock >>"\$W/sup.log" 2>&1 &
    echo \$! > "\$W/sup.pid" ;;
  stop)
    p=\$(cat "\$W/sup.pid" 2>/dev/null) || exit 0
    [ -n "\$p" ] || exit 0
    kill -TERM "\$p" 2>/dev/null
    for _ in \$(seq 1 150); do kill -0 "\$p" 2>/dev/null || break; sleep 0.2; done
    kill -KILL -- "-\$p" 2>/dev/null; kill -KILL "\$p" 2>/dev/null
    rm -f "\$W/sup.pid"; exit 0 ;;
  running)
    p=\$(cat "\$W/sup.pid" 2>/dev/null) && [ -n "\$p" ] && kill -0 "\$p" 2>/dev/null ;;
esac
EOF
    chmod +x "$W/stackctl"

    export ROOT=$R BIN=$R/bin DATA=$R/data SYSLIB=$R/scripts
    export BACKUP_ROOT=$W/upgrade SOCKET_DIR=$SOCK
    export STOP_STACK="$W/stackctl stop" START_STACK="$W/stackctl start" STACK_RUNNING="$W/stackctl running"
    export STACK_PROCS="$R/bin/chibio-"
    export BINS="$NEEDED"
    CTL=$R/bin/chibioctl

    "$W/stackctl" start
    for _ in $(seq 1 120); do [ -S "$SOCK/control.sock" ] && break; sleep 0.5; done
    [ -S "$SOCK/control.sock" ] || { echo "the stack did not start:"; tail -30 "$W/sup.log"; return 1; }
    for _ in $(seq 1 120); do
        "$CTL" --socket-dir "$SOCK" status 2>/dev/null | grep -qE '^M0|  M0 ' && break; sleep 0.5
    done

    "$CTL" --socket-dir "$SOCK" experiment create "upgrade test" >/dev/null || { echo "create failed"; return 1; }
    for r in M0 M3; do
        "$CTL" --socket-dir "$SOCK" reactor $r join --std >/dev/null || { echo "join $r failed"; return 1; }
    done
    for r in M0 M3; do
        for _ in $(seq 1 120); do
            "$CTL" --socket-dir "$SOCK" reactor $r status 2>/dev/null | grep -q '^run/joined = true' && break
            sleep 0.5
        done
        "$CTL" --socket-dir "$SOCK" reactor $r set thermostat.target 25 >/dev/null 2>&1
        for s in thermostat chemostat od; do
            "$CTL" --socket-dir "$SOCK" reactor $r activate $s >/dev/null 2>&1
        done
    done
    sleep 25            # let the handlers run: timers, last-runs, records
    EXP=$(ls -1 "$R/data/experiments" | head -1)
    [ -n "$EXP" ] || { echo "no experiment folder"; return 1; }
    return 0
}

t_exp()   { "$CTL" --socket-dir "$SOCK" reactor "$1" status 2>/dev/null |
                sed -n 's|^run/last_run/[^ ]* = ||p' | sort -g | tail -1; }
actives() { "$CTL" --socket-dir "$SOCK" reactor "$1" status 2>/dev/null |
                sed -n 's|^run/active/\(.*\) = true$|\1|p' | sort | paste -sd, -; }
version() { "$R/bin/chibioctl" --version 2>&1 | head -1 | awk '{print $NF}'; }
# Only with the stack stopped: chibioctl refuses --offline while it runs.
offsql()  { "$R/bin/chibioctl" --socket-dir "$SOCK" --offline --data-dir "$R/data" db query --experiment "$EXP" "$@" \
                2>/dev/null | tail -n +2 | head -1; }

# ============================================================== scenario A
echo "== A: upgrading while the experiment is open"
setup || { echo "SET-UP FAILED"; exit 1; }
note "experiment $EXP on version $(version)"
A_T0=$(t_exp M0); A_M0=$(actives M0); A_M3=$(actives M3)
note "M0 active [$A_M0] at t_exp $A_T0; M3 active [$A_M3]"
[ -n "$A_M0" ] || bad "no active scripts before the upgrade"

"$UPGRADE" --new-bin "$NEW_BIN" --new-lib "$NEW_LIB" --experiment "$EXP" --yes
check "the upgrade exits 0" "$?" "0"
check "the new binaries are in place" "$(version)" "$NEW_VER"
check "M0 kept its active scripts" "$(actives M0)" "$A_M0"
check "M3 kept its active scripts" "$(actives M3)" "$A_M3"
A_T1=$(t_exp M0)
if [ -n "$A_T1" ] && awk "BEGIN{exit !($A_T1 > $A_T0)}"
then ok "t_exp moved on ($A_T0 -> $A_T1)"; else bad "t_exp did not move on ($A_T0 -> ${A_T1:-none})"; fi
if grep -q declare_variable "$R/data/experiments/$EXP/scripts/std/od.rhai"
then ok "the experiment's od.rhai is the new one"; else bad "the experiment's od.rhai was not replaced"; fi
if grep -q declare_variable "$R/scripts/std/od.rhai"
then ok "the system script library is the new one"; else bad "the system script library was not updated"; fi

"$W/stackctl" stop >/dev/null 2>&1
sleep 2
check "no state row has a stale hash" \
      "$(offsql "SELECT count(*) FROM state WHERE key LIKE 'run/config/%'
                 AND json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)")" "0"
check "no member entry has a stale hash" \
      "$(offsql "SELECT count(*) FROM members m, json_each(m.scripts)
                 WHERE json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)")" "0"
# A resume keeps the experiment's own timeline. It need not add a time_base
# segment (it does not when the machine did not reboot), so what is checked
# is that the first segment is still there and t_exp carried on, above.
check "the experiment's time base is still there" \
      "$(offsql "SELECT count(*) > 0 FROM time_base")" "1"
note "time_base segments: $(offsql "SELECT count(*) FROM time_base")"
recs=$(offsql "SELECT count(*) FROM records")
if [ "${recs:-0}" -gt 0 ]; then ok "the records survived ($recs)"; else bad "no records in the database"; fi
echo

# ============================================================== scenario B
echo "== B: a failing upgrade must roll back"
setup || { echo "SET-UP FAILED"; exit 1; }
note "experiment $EXP on version $(version)"
B_M0=$(actives M0); B_T0=$(t_exp M0)
BROKEN=$W/broken-bin; mkdir -p "$BROKEN"
for b in $NEEDED; do cp -a "$NEW_BIN/$b" "$BROKEN/"; done
printf '#!/bin/sh\nexit 1\n' > "$BROKEN/chibio-supervisor"; chmod +x "$BROKEN/chibio-supervisor"

"$UPGRADE" --new-bin "$BROKEN" --new-lib "$NEW_LIB" --experiment "$EXP" --yes
rc=$?
if [ "$rc" != 0 ]; then ok "the upgrade failed, as intended (exit $rc)"; else bad "the broken upgrade exited 0"; fi
check "the old binaries are back" "$(version)" "$OLD_VER"
if ! grep -q declare_variable "$R/data/experiments/$EXP/scripts/std/od.rhai"
then ok "the experiment's od.rhai is the old one again"; else bad "the experiment kept the new od.rhai"; fi
if ! grep -q declare_variable "$R/scripts/std/od.rhai"
then ok "the system script library is the old one again"; else bad "the system script library kept the new scripts"; fi
check "M0 has its active scripts again" "$(actives M0)" "$B_M0"
B_T1=$(t_exp M0)
if [ -n "$B_T1" ] && awk "BEGIN{exit !($B_T1 > $B_T0)}"
then ok "the old stack resumed and is running ($B_T0 -> $B_T1)"; else bad "the old stack did not resume ($B_T0 -> ${B_T1:-none})"; fi
if find "$BACKUP_ROOT" -name experiment.sqlite 2>/dev/null | grep -q .
then ok "the backup of the experiment was kept"; else bad "no backup left behind"; fi
if find "$BACKUP_ROOT" -maxdepth 1 -name 'failed-*' 2>/dev/null | grep -q .
then ok "the modified experiment folder was moved aside"; else bad "no failed-* folder"; fi
echo

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
