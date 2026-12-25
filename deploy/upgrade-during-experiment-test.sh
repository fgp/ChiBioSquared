#!/bin/bash
# Exercises deploy/upgrade-during-experiment.sh end to end on the simulated
# HAL, with no hardware: it builds a fake installation in the device's
# layout (bin/, the system script library scripts/, data/ with the user's
# library data/scripts/) from an OLD build, runs an experiment in it, and
# then upgrades that installation to a NEW build while the experiment is
# open.
#
# Usage:
#   upgrade-during-experiment-test.sh OLD_BIN NEW_BIN OLD_LIB NEW_LIB
#     OLD_BIN  directory with the old binaries (target/debug of the old tree,
#              or the binaries copied off the device): CHIBIO_STACK_BINS of
#              deploy/env.sh
#     NEW_BIN  the same for the new tree
#     OLD_LIB  the old system script library (the dir that holds std/)
#     NEW_LIB  the same for the new tree
# The versions expected are those the two chibioctl print (--version).
#
# Three scenarios:
#   A  a real upgrade: it must succeed, and the experiment must resume with
#      the same active scripts, a later t_exp, the new system scripts and the
#      user's script unchanged in its copy, and script records (table
#      `scripts`: hashes and declarations) identical to those of an
#      experiment created afterwards on the new version
#   C  a dry run must change nothing; a new library that lacks a script of
#      the copy, or one in which a script the experiment runs does not load,
#      must be refused by the preflight, which changes nothing
#   B  a failing upgrade (the new supervisor refuses to start): it must roll
#      back to the old binaries and the old scripts, restore the experiment
#      folder from the copy, keep the backup, and bring the old stack back
#      with the experiment resumed
set -uo pipefail

OLD_BIN=${1:?OLD_BIN} NEW_BIN=${2:?NEW_BIN} OLD_LIB=${3:?OLD_LIB} NEW_LIB=${4:?NEW_LIB}
HERE=$(cd "$(dirname "$0")" && pwd)
UPGRADE=$HERE/upgrade-during-experiment.sh
[ -x "$UPGRADE" ] || { echo "no $UPGRADE"; exit 2; }
for d in "$OLD_BIN" "$NEW_BIN" "$OLD_LIB" "$NEW_LIB"; do
    [ -d "$d" ] || { echo "no such directory: $d"; exit 2; }
done
OLD_BIN=$(cd "$OLD_BIN" && pwd) NEW_BIN=$(cd "$NEW_BIN" && pwd)
OLD_LIB=$(cd "$OLD_LIB" && pwd) NEW_LIB=$(cd "$NEW_LIB" && pwd)

# What deploy.sh puts on the device (CHIBIO_STACK_BINS), as the upgrade reads it.
NEEDED=$(sed -n '/^CHIBIO_STACK_BINS=(/,/)/p' "$HERE/env.sh" | sed 's/^CHIBIO_STACK_BINS=//; s/[()]//g' | tr -s ' \n' ' ')
[ -n "${NEEDED// /}" ] || { echo "no CHIBIO_STACK_BINS in $HERE/env.sh"; exit 2; }
OLD_VER=$("$OLD_BIN/chibioctl" --version | awk '{print $NF}')
NEW_VER=$("$NEW_BIN/chibioctl" --version | awk '{print $NF}')
echo "old: $OLD_VER ($OLD_BIN, $OLD_LIB); new: $NEW_VER ($NEW_BIN, $NEW_LIB)"
cmp -s "$OLD_BIN/chibio-supervisor" "$NEW_BIN/chibio-supervisor" &&
    echo "NOTE: the old and the new binaries are the same: the checks cannot tell them apart"

PASS=0 FAIL=0
ok()   { echo "   ok   $*"; PASS=$((PASS+1)); }
bad()  { echo "   FAIL $*"; FAIL=$((FAIL+1)); }
note() { echo "   --   $*"; }
# (A value of several lines is shown by its number of lines.)
check(){ local v=$2; [ "$(wc -l <<<"$v")" -gt 1 ] && v="$(wc -l <<<"$v") lines"
         if [ "$2" = "$3" ]; then ok "$1 ($v)"; else bad "$1: expected '$3', got '$2'"; fi; }
yes_() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

# The user's script of the test (in the user library, data/scripts).
USER_SCRIPT=mine/probe.rhai
user_script() {
    cat <<'EOF'
// A user script of the upgrade test: it only declares a setting.
describe(#{ title: "Probe (user script)", description: "A user script of the upgrade test." });
declare_variable("level", #{ direction: "input", defaultvalue: 1.0, min: 0.0, max: 2.0 });
EOF
}

W=
teardown() {
    [ -n "${W:-}" ] || return 0
    [ -x "$W/stackctl" ] && "$W/stackctl" stop >/dev/null 2>&1
    rm -rf "$W"; W=
}
trap teardown EXIT

C() { "$R/bin/chibioctl" --socket-dir "$SOCK" "$@"; }
slot_up() { C status 2>/dev/null | awk -v s="$1" '$2 == s { f = 1 } END { exit !f }'; }
# The manager confirmed the reactor's run (`reactor status`'s first line).
joined() { C reactor "$1" status 2>/dev/null | head -1 | grep -q ': running in '; }

# A fake installation plus a running experiment on the old build.
setup() {
    teardown
    W=$(mktemp -d /tmp/upgtest.XXXXXX)       # sockets need a short path
    R=$W/root; SOCK=$W/s
    mkdir -p "$R/bin" "$R/data/scripts/$(dirname "$USER_SCRIPT")" "$SOCK"
    for b in $NEEDED; do
        [ -x "$OLD_BIN/$b" ] || { echo "no $OLD_BIN/$b"; return 1; }
        cp -a "$OLD_BIN/$b" "$R/bin/"
    done
    cp -a "$OLD_LIB" "$R/scripts"
    user_script > "$R/data/scripts/$USER_SCRIPT"
    touch "$W/ntp"

    # The device's layout: the system library passed as such, the user's
    # library the supervisor's default (<data>/scripts).
    cat > "$W/stackctl" <<EOF
#!/bin/bash
R=$R; SOCK=$SOCK; W=$W
case "\$1" in
  start)
    setsid "\$R/bin/chibio-supervisor" --backend sim --sim-reactors M0,M3 --sim-initial-temp 25 \\
        --socket-dir "\$SOCK" --data-dir "\$R/data" --system-script-dir "\$R/scripts" \\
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

    export ROOT=$R BIN=$R/bin DATA=$R/data SYSLIB=$R/scripts CONF=/nonexistent
    export BACKUP_ROOT=$W/upgrade SOCKET_DIR=$SOCK
    export STOP_STACK="$W/stackctl stop" START_STACK="$W/stackctl start" STACK_RUNNING="$W/stackctl running"
    unset BINS STACK_PROCS USERLIB

    "$W/stackctl" start
    for _ in $(seq 1 120); do [ -S "$SOCK/control.sock" ] && break; sleep 0.5; done
    [ -S "$SOCK/control.sock" ] || { echo "the stack did not start:"; tail -30 "$W/sup.log"; return 1; }
    for r in M0 M3; do
        for _ in $(seq 1 120); do slot_up $r && break; sleep 0.5; done
    done

    C experiment create "upgrade test" >/dev/null || { echo "create failed"; return 1; }
    for r in M0 M3; do
        C reactor $r join --std >/dev/null || { echo "join $r failed"; return 1; }
    done
    for r in M0 M3; do
        for _ in $(seq 1 120); do
            joined $r && break
            sleep 0.5
        done
        C reactor $r set thermostat.target 25 >/dev/null 2>&1
        for s in thermostat chemostat od; do
            C reactor $r activate $s >/dev/null 2>&1
        done
    done
    # A user script in a reactor's run configuration (not in its member row).
    C reactor M3 add-script "$USER_SCRIPT" >/dev/null || { echo "add-script $USER_SCRIPT failed"; return 1; }
    sleep 25            # let the handlers run: timers, last-runs, records
    EXP=$(ls -1 "$R/data/experiments" | head -1)
    [ -n "$EXP" ] || { echo "no experiment folder"; return 1; }
    return 0
}

t_exp()   { C state "$1" --prefix run/last_run/ 2>/dev/null | sed -n 's|^run/last_run/[^ ]* = ||p' | sort -g | tail -1; }
actives() { C state "$1" --prefix run/active/ 2>/dev/null | sed -n 's|^run/active/\(.*\) = true$|\1|p' | sort | paste -sd, -; }
# The script $2 is in a member's scripts (what a resume joins with) and in
# the running reactor's (its run/active key).
has_config() { C db query --experiment "$EXP" "SELECT count(*) FROM members m, json_each(m.scripts) e
                                              WHERE json_extract(e.value, '\$.name') = ?1" --param "\"$2\"" 2>/dev/null |
                   tail -n +2 | grep -qx 1 &&
               C state "$1" --prefix "run/active/$2" 2>/dev/null | grep -q "^run/active/$2 = "; }
version() { "$R/bin/chibioctl" --version 2>&1 | head -1 | awk '{print $NF}'; }
# Every binary of the installation is the one in directory $1.
bins_are() { local b; for b in $NEEDED; do cmp -s "$R/bin/$b" "$1/$b" || return 1; done; }
# "path<TAB>sha256" of the scripts under $1.
tree() { (cd "$1" && find . -name '*.rhai' -type f | sed 's|^\./||' | LC_ALL=C sort | while read -r p; do
             printf '%s\t%s\n' "$p" "$(sha256sum "$p" | cut -d' ' -f1)"; done); }
# The system scripts of the copy are those of library $1.
copy_has_lib() { local p; (cd "$1" && find . -name '*.rhai' -type f | sed 's|^\./||') | while read -r p; do
                     cmp -s "$1/$p" "$R/data/experiments/$EXP/scripts/$p" || exit 1; done; }
# SQL with the stack stopped (chibioctl refuses --offline while it runs):
# all rows, or the first cell.
offrows() { local e=$1; shift
            "$R/bin/chibioctl" --socket-dir "$SOCK" --offline --data-dir "$R/data" db query --experiment "$e" "$@" \
                2>/dev/null | tail -n +2; }
offsql()  { offrows "$EXP" "$@" | head -1; }
SCRIPTS_SQL="SELECT path, sha256, info, error FROM scripts ORDER BY path"

# ============================================================== scenario A
echo "== A: upgrading while the experiment is open"
setup || { echo "SET-UP FAILED"; exit 1; }
note "experiment $EXP on version $(version)"
A_T0=$(t_exp M0); A_M0=$(actives M0); A_M3=$(actives M3)
note "M0 active [$A_M0] at t_exp $A_T0; M3 active [$A_M3]"
[ -n "$A_M0" ] || bad "no active scripts before the upgrade"
yes_ "M3 runs the user script before the upgrade" "has_config M3 probe"
A_USER=$(sha256sum "$R/data/experiments/$EXP/scripts/$USER_SCRIPT" | cut -d' ' -f1)

"$UPGRADE" --new-bin "$NEW_BIN" --new-lib "$NEW_LIB" --experiment "$EXP" --yes
check "the upgrade exits 0" "$?" "0"
check "the version in place" "$(version)" "$NEW_VER"
yes_ "the new binaries are in place" "bins_are '$NEW_BIN'"
check "M0 kept its active scripts" "$(actives M0)" "$A_M0"
check "M3 kept its active scripts" "$(actives M3)" "$A_M3"
yes_ "M3 still has the user script" "has_config M3 probe"
A_T1=$(t_exp M0)
if [ -n "$A_T1" ] && awk "BEGIN{exit !($A_T1 > $A_T0)}"
then ok "t_exp moved on ($A_T0 -> $A_T1)"; else bad "t_exp did not move on ($A_T0 -> ${A_T1:-none})"; fi
yes_ "the experiment's copy has the new system library" "copy_has_lib '$NEW_LIB'"
check "the experiment's copy kept the user script" \
      "$(sha256sum "$R/data/experiments/$EXP/scripts/$USER_SCRIPT" | cut -d' ' -f1)" "$A_USER"
yes_ "the system script library is the new one" "diff -r '$NEW_LIB' '$R/scripts' >/dev/null"

# An experiment created now, on the new version with the same libraries,
# records its copy as the upgrade should have.
C experiment end >/dev/null || bad "could not end the experiment"
C experiment create "after the upgrade" >/dev/null || bad "could not create a second experiment"
FRESH=$(ls -1 "$R/data/experiments" | grep -vxF "$EXP" | head -1)
"$W/stackctl" stop >/dev/null 2>&1
sleep 2
check "the copy is that of a new experiment" \
      "$(diff <(tree "$R/data/experiments/$EXP/scripts") <(tree "$R/data/experiments/$FRESH/scripts") >/dev/null && echo same)" same
UPG_ROWS=$(offrows "$EXP" "$SCRIPTS_SQL"); FRESH_ROWS=$(offrows "$FRESH" "$SCRIPTS_SQL")
if [ -n "$UPG_ROWS" ] && [ "$UPG_ROWS" = "$FRESH_ROWS" ]
then ok "the scripts table (hashes, declarations) is that of a new experiment ($(wc -l <<<"$UPG_ROWS") rows)"
else bad "the scripts table differs from a new experiment's:"; diff <(echo "$UPG_ROWS") <(echo "$FRESH_ROWS") | head -20
fi
check "no member entry has a stale hash" \
      "$(offsql "SELECT count(*) FROM members m, json_each(m.scripts)
                 WHERE json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)")" "0"
# master writes a time_base row per boot (at its first resume), not per
# restart: without a reboot the upgrade adds none.
check "time_base has one segment (no reboot)" "$(offsql "SELECT count(*) FROM time_base")" "1"
recs=$(offsql "SELECT count(*) FROM records")
if [ "${recs:-0}" -gt 0 ]; then ok "the records survived ($recs)"; else bad "no records in the database"; fi
echo

# ============================================================== scenario C
echo "== C: a dry run changes nothing; libraries the preflight must refuse"
setup || { echo "SET-UP FAILED"; exit 1; }
C_TREE=$(tree "$R/data/experiments/$EXP/scripts")
unchanged() {
    yes_ "the binaries are untouched" "bins_are '$OLD_BIN'"
    check "the experiment's copy is untouched" "$(tree "$R/data/experiments/$EXP/scripts")" "$C_TREE"
    yes_ "the system script library is untouched" "diff -r '$OLD_LIB' '$R/scripts' >/dev/null"
    yes_ "the stack still runs" "'$W/stackctl' running"
}
"$UPGRADE" --new-bin "$NEW_BIN" --new-lib "$NEW_LIB" --experiment "$EXP" --dry-run >"$W/c0.log" 2>&1
check "the dry run exits 0" "$?" "0"
unchanged
SHORT=$W/short-lib; cp -a "$NEW_LIB" "$SHORT"; rm -f "$SHORT/std/zigzag.rhai"
"$UPGRADE" --new-bin "$NEW_BIN" --new-lib "$SHORT" --experiment "$EXP" --yes >"$W/c1.log" 2>&1
rc=$?
if [ "$rc" != 0 ]; then ok "a library without zigzag.rhai is refused (exit $rc)"; else bad "the upgrade went ahead"; fi
if grep -q "has no std/zigzag.rhai" "$W/c1.log"; then ok "for the missing script"; else bad "for another reason:"; tail -5 "$W/c1.log"; fi
unchanged
BROKEN_LIB=$W/broken-lib; cp -a "$NEW_LIB" "$BROKEN_LIB"; echo 'this is not rhai (' >> "$BROKEN_LIB/std/od.rhai"
"$UPGRADE" --new-bin "$NEW_BIN" --new-lib "$BROKEN_LIB" --experiment "$EXP" --yes >"$W/c2.log" 2>&1
rc=$?
if [ "$rc" != 0 ]; then ok "a library whose od.rhai does not load is refused (exit $rc)"; else bad "the upgrade went ahead"; fi
if grep -q "do not load in the new version" "$W/c2.log"; then ok "for the script that does not load"; else bad "for another reason:"; tail -5 "$W/c2.log"; fi
unchanged
echo

# ============================================================== scenario B
echo "== B: a failing upgrade must roll back"
note "experiment $EXP on version $(version)"
B_M0=$(actives M0); B_T0=$(t_exp M0)
B_TREE=$(tree "$R/data/experiments/$EXP/scripts")
B_ROWS=$(C db query --experiment "$EXP" "$SCRIPTS_SQL" | tail -n +2)
BROKEN=$W/broken-bin; mkdir -p "$BROKEN"
for b in $NEEDED; do cp -a "$NEW_BIN/$b" "$BROKEN/"; done
printf '#!/bin/sh\nexit 1\n' > "$BROKEN/chibio-supervisor"; chmod +x "$BROKEN/chibio-supervisor"

"$UPGRADE" --new-bin "$BROKEN" --new-lib "$NEW_LIB" --experiment "$EXP" --yes
rc=$?
if [ "$rc" != 0 ]; then ok "the upgrade failed, as intended (exit $rc)"; else bad "the broken upgrade exited 0"; fi
check "the old version is back" "$(version)" "$OLD_VER"
yes_ "the old binaries are back" "bins_are '$OLD_BIN'"
check "the experiment's copy is the old one again" "$(tree "$R/data/experiments/$EXP/scripts")" "$B_TREE"
yes_ "the system script library is the old one again" "diff -r '$OLD_LIB' '$R/scripts' >/dev/null"
check "M0 has its active scripts again" "$(actives M0)" "$B_M0"
B_T1=$(t_exp M0)
if [ -n "$B_T1" ] && awk "BEGIN{exit !($B_T1 > $B_T0)}"
then ok "the old stack resumed and is running ($B_T0 -> $B_T1)"; else bad "the old stack did not resume ($B_T0 -> ${B_T1:-none})"; fi
check "the scripts table is the old one again" "$(C db query --experiment "$EXP" "$SCRIPTS_SQL" | tail -n +2)" "$B_ROWS"
if find "$BACKUP_ROOT" -name experiment.sqlite 2>/dev/null | grep -q .
then ok "the backup of the experiment was kept"; else bad "no backup left behind"; fi
if find "$BACKUP_ROOT" -maxdepth 1 -name 'failed-*' 2>/dev/null | grep -q .
then ok "the modified experiment folder was moved aside"; else bad "no failed-* folder"; fi
echo

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
