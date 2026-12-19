#!/bin/bash
# Replaces the running stack with a newer build WITHOUT ending the open
# experiment, and rolls back if anything goes wrong.
#
# This is deliberately outside the design: design.md says the experiment's
# copy of the script library is "never changed afterwards", and the project
# assumes in-flight state need not survive a version change (CLAUDE.md, "No
# software upgrades during an experiment"). Nothing in the test suite covers
# this path. It exists for the one case where a running experiment is worth
# more than the rule.
#
# What it does, in order:
#   1. preflight: binaries, scripts, stored hashes, disk, the running stack
#   2. snapshot what runs now (joined reactors, active scripts, t_exp)
#   3. back up the old binaries
#   4. stop the stack (cleanly, so `clean_stop` is written)
#   5. copy the experiment folder (database and its copy of the scripts)
#   6. copy the new scripts over the experiment's copy
#   7. patch the stored SHA-256 in the three places that hold it:
#      the `scripts` table, the `run/config/*` rows of `state`, `members`
#   8. move the new binaries and the new system script library in
#   9. start the stack and check that the experiment resumed
#
# On any failure from step 4 on: stop the stack, MOVE the modified experiment
# folder aside, COPY the backup back (the backup itself is kept), copy the
# old binaries back, start the old stack and check that it resumed.
#
# Usage:
#   upgrade-during-experiment.sh --new-bin DIR --new-lib DIR [options]
#     --new-bin DIR      new binaries (chibio-*, chibioctl)
#     --new-lib DIR      new system script library (the dir that holds std/)
#     --experiment NAME  experiment folder (default: the only one there is)
#     --dry-run          preflight and plan only; change nothing
#     --check            preflight only, then exit
#     --yes              do not ask for confirmation
# Environment, for running this somewhere other than the device:
#   ROOT BIN DATA SYSLIB BACKUP_ROOT SOCKET_DIR
#   STOP_STACK START_STACK STACK_RUNNING   (commands)
set -uo pipefail

ROOT=${ROOT:-/root/chibio}
BIN=${BIN:-$ROOT/bin}
DATA=${DATA:-$ROOT/data}
SYSLIB=${SYSLIB:-$ROOT/scripts}       # the system script library new runs use
BACKUP_ROOT=${BACKUP_ROOT:-$ROOT/upgrade}
SOCKET_DIR=${SOCKET_DIR:-/run/chibio}
STOP_STACK=${STOP_STACK:-"systemctl stop chibiosq-web chibiosq"}
START_STACK=${START_STACK:-"systemctl start chibiosq chibiosq-web"}
STACK_RUNNING=${STACK_RUNNING:-"systemctl is-active --quiet chibiosq"}
# Processes that must be gone before the stack counts as stopped.
STACK_PROCS=${STACK_PROCS:-"chibio-(supervisor|hal|reactor|manager|datalogger|web)"}

NEWBIN= NEWLIB= EXP= DRY=0 CHECK=0 ASSUME_YES=0
# Everything the device keeps in bin/: the diagnostic clients too, because
# the command queue refuses a client built at another version.
BINS=${BINS:-"chibio-supervisor chibio-hal chibio-datalogger chibio-reactor chibio-manager chibio-web chibioctl chibio-hal-client chibio-hal-diag"}

while [ $# -gt 0 ]; do
    case "$1" in
        --new-bin) NEWBIN=$2; shift 2 ;;
        --new-lib) NEWLIB=$2; shift 2 ;;
        --experiment) EXP=$2; shift 2 ;;
        --dry-run) DRY=1; shift ;;
        --check) CHECK=1; shift ;;
        --yes) ASSUME_YES=1; shift ;;
        -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

TS=$(date +%Y-%m-%dT%H-%M-%S)
BACKUP=$BACKUP_ROOT/$TS
LOG=/dev/null
STAGE=start                 # how far we got; the rollback undoes only that
EXPDIR= BACKUP_EXP= SEGMENTS_BEFORE=

say() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
die() { echo "[$(date +%H:%M:%S)] FAILED: $*" | tee -a "$LOG" >&2; exit 1; }
run() { if [ "$DRY" = 1 ]; then echo "  would run: $*"; else "$@"; fi; }

# ------------------------------------------------------------------ helpers
ctl()      { "$CTL" --socket-dir "$SOCKET_DIR" "$@"; }
# SQL through the running stack (the manager owns the database) …
sql_live() { ctl db query --experiment "$EXP" "$@"; }
# … and directly, which chibioctl refuses while the stack runs.
sql_off()  { "$CTL" --socket-dir "$SOCKET_DIR" --offline --data-dir "$DATA" db query --experiment "$EXP" "$@"; }
# chibioctl prints a header line and then the rows.
scalar()   { tail -n +2 | head -1 | tr -d '\r'; }

slots()         { ctl status 2>/dev/null | awk '$2 ~ /^M[0-9]+$/ { print $2 }'; }
is_joined()     { ctl reactor "$1" status 2>/dev/null | grep -q '^run/joined = true'; }
active_scripts(){ ctl reactor "$1" status 2>/dev/null |
                      sed -n 's|^run/active/\(.*\) = true$|\1|p' | sort | paste -sd, -; }
# The newest experiment time the reactor has recorded for any handler.
reactor_t_exp() { ctl reactor "$1" status 2>/dev/null |
                      sed -n 's|^run/last_run/[^ ]* = ||p' | sort -g | tail -1; }

wait_stack_down() {
    local secs=$1
    for _ in $(seq 1 "$secs"); do
        if ! $STACK_RUNNING; then
            command -v pgrep >/dev/null || return 0
            pgrep -f "$STACK_PROCS" >/dev/null || return 0
        fi
        sleep 1
    done
    return 1
}
wait_stack_up() {
    local secs=$1
    for _ in $(seq 1 "$secs"); do
        ctl status >/dev/null 2>&1 && return 0
        sleep 1
    done
    return 1
}
# Every reactor that was joined is joined again, with the same active
# scripts, and its experiment time has moved past where it stopped.
verify_resume() {
    local secs=$1 r want t0 have t1 ok
    for _ in $(seq 1 "$secs"); do
        ok=1
        while read -r r want t0; do
            [ -n "$r" ] || continue
            is_joined "$r"                || { ok=0; break; }
            have=$(active_scripts "$r")
            [ "$have" = "$want" ]         || { ok=0; break; }
            t1=$(reactor_t_exp "$r")
            [ -n "$t1" ]                  || { ok=0; break; }
            awk "BEGIN{exit !($t1 > $t0)}" || { ok=0; break; }
        done < "$BACKUP/pre-state.tsv"
        [ "$ok" = 1 ] && return 0
        sleep 2
    done
    return 1
}

# ---------------------------------------------------------------- rollback
rollback() {
    local why=$1 aside
    echo | tee -a "$LOG"
    say "ROLLBACK ($why), from stage '$STAGE'"
    case "$STAGE" in
        start|preflight) say "nothing was changed; no rollback needed"; return 0 ;;
    esac

    say "stopping the stack"
    $STOP_STACK >>"$LOG" 2>&1
    wait_stack_down 180 || say "WARNING: the stack did not stop; going on anyway"

    if [ -n "$BACKUP_EXP" ] && [ -d "$BACKUP_EXP" ] && [ "$STAGE" != binaries-backed-up ]; then
        aside=$BACKUP_ROOT/failed-$TS
        say "moving the modified experiment folder to $aside/"
        mkdir -p "$aside" && mv "$EXPDIR" "$aside/" || say "WARNING: could not move $EXPDIR aside"
        say "copying the backup of the experiment folder back into place (the backup is kept)"
        cp -a "$BACKUP_EXP" "$EXPDIR" || say "WARNING: could not restore the experiment folder"
    fi

    if [ -d "$BACKUP/bin" ]; then
        say "copying the old binaries back"
        cp -a "$BACKUP/bin/." "$BIN/" || say "WARNING: could not restore the binaries"
    fi
    if [ -d "$BACKUP/syslib" ] && [ -d "$SYSLIB" ]; then
        say "copying the old system script library back"
        cp -a "$BACKUP/syslib/." "$SYSLIB/" || say "WARNING: could not restore $SYSLIB"
    fi

    say "starting the old stack"
    $START_STACK >>"$LOG" 2>&1
    if wait_stack_up 240; then
        say "the old stack answers"
        if verify_resume 300; then
            say "and the experiment resumed on the old stack"
        else
            say "WARNING: the experiment did NOT resume; look at the journal and $BACKUP"
        fi
    else
        say "WARNING: the old stack did not come up; look at the journal and $BACKUP"
    fi
    say "backup kept in $BACKUP"
}

trap 'rc=$?; [ $rc -eq 0 ] || { rollback "exit code $rc"; exit $rc; }' EXIT

# ---------------------------------------------------------------- preflight
STAGE=preflight
[ -n "$NEWBIN" ] && [ -n "$NEWLIB" ] || die "--new-bin and --new-lib are required"
[ -d "$NEWBIN" ]     || die "no such directory: $NEWBIN"
[ -d "$NEWLIB/std" ] || die "$NEWLIB has no std/ (pass the directory that holds std/)"
[ -d "$DATA/experiments" ] || die "no such directory: $DATA/experiments"

CTL=$BIN/chibioctl
[ -x "$CTL" ] || die "no chibioctl at $CTL"
for b in $BINS; do [ -x "$NEWBIN/$b" ] || die "missing or not executable: $NEWBIN/$b"; done

if [ -z "$EXP" ]; then
    n=$(find "$DATA/experiments" -maxdepth 1 -mindepth 1 -type d | wc -l)
    [ "$n" = 1 ] || die "$n experiment folders in $DATA/experiments: pass --experiment"
    EXP=$(find "$DATA/experiments" -maxdepth 1 -mindepth 1 -type d -printf '%f\n')
fi
EXPDIR=$DATA/experiments/$EXP
[ -d "$EXPDIR" ] || die "no such experiment folder: $EXPDIR"
[ -f "$EXPDIR/experiment.sqlite" ] || die "no experiment.sqlite in $EXPDIR"

mkdir -p "$BACKUP" || die "cannot create $BACKUP"
LOG=$BACKUP/upgrade.log
say "experiment: $EXP"
say "backup dir: $BACKUP"
say "old chibioctl: $("$CTL" --version 2>&1 | head -1)"
say "new chibioctl: $("$NEWBIN/chibioctl" --version 2>&1 | head -1)"

$STACK_RUNNING          || die "the stack is not running; this upgrades a RUNNING stack"
ctl status >/dev/null 2>&1 || die "the stack does not answer on $SOCKET_DIR"

# Every script of the experiment's copy must exist in the new library.
mapfile -t EXPSCRIPTS < <(cd "$EXPDIR/scripts" && find . -name '*.rhai' | sed 's|^\./||' | sort)
[ "${#EXPSCRIPTS[@]}" -gt 0 ] || die "no .rhai files in $EXPDIR/scripts"
for p in "${EXPSCRIPTS[@]}"; do
    [ -f "$NEWLIB/$p" ] || die "the new library has no $p, which the experiment's copy has"
done

# Old and new hash of every one of them.
: > "$BACKUP/hashes.tsv"
CHANGED=0
for p in "${EXPSCRIPTS[@]}"; do
    old=$(sha256sum "$EXPDIR/scripts/$p" | cut -d' ' -f1)
    new=$(sha256sum "$NEWLIB/$p" | cut -d' ' -f1)
    printf '%s\t%s\t%s\n' "$p" "$old" "$new" >> "$BACKUP/hashes.tsv"
    [ "$old" = "$new" ] || CHANGED=$((CHANGED+1))
done
say "scripts in the experiment's copy: ${#EXPSCRIPTS[@]}, of which $CHANGED differ from the new library"
[ "$CHANGED" -gt 0 ] || say "NOTE: no script differs; only the binaries would change"

# The stored hashes must match those files as they are now: if they already
# disagree, something else is wrong and this is not the tool for it.
while IFS=$'\t' read -r p old new; do
    stored=$(sql_live "SELECT sha256 FROM scripts WHERE path = ?1" --param "\"$p\"" | scalar)
    [ "$stored" = "$old" ] || die "the database has $stored for $p, the file hashes to $old: refusing"
done < "$BACKUP/hashes.tsv"
say "the database agrees with the experiment's script copy"

SEGMENTS_BEFORE=$(sql_live "SELECT count(*) FROM time_base" | scalar)
say "time_base segments now: $SEGMENTS_BEFORE"

# Space for the backup: the experiment folder and the binaries, twice over.
need=$(( $(du -sk "$EXPDIR" | cut -f1) + $(du -sk "$BIN" | cut -f1) ))
free=$(df -k --output=avail "$ROOT" | tail -1)
say "the backup needs about $((need/1024)) MB; $((free/1024)) MB free"
[ "$free" -gt $((need * 2)) ] || die "not enough free space"

# What runs now, for the check after the restart.
: > "$BACKUP/pre-state.tsv"
for r in $(slots); do
    if ! is_joined "$r"; then say "reactor $r: not joined, left out of the check"; continue; fi
    a=$(active_scripts "$r"); t=$(reactor_t_exp "$r")
    [ -n "$a" ] && [ -n "$t" ] || { say "reactor $r: joined but active='$a' t_exp='$t', left out"; continue; }
    printf '%s\t%s\t%s\n' "$r" "$a" "$t" >> "$BACKUP/pre-state.tsv"
    say "reactor $r: active [$a] at t_exp $t"
done
[ -s "$BACKUP/pre-state.tsv" ] || die "no joined reactor found: there is nothing to resume"

say "preflight OK"
[ "$CHECK" = 1 ] && { trap - EXIT; exit 0; }

if [ "$ASSUME_YES" != 1 ] && [ "$DRY" != 1 ]; then
    echo
    echo "This stops the stack, changes the open experiment '$EXP' and swaps the binaries."
    echo "While the stack is down the reactors lose power: no stirring, no heating."
    printf "Type 'upgrade' to go ahead: "
    read -r answer
    [ "$answer" = upgrade ] || die "not confirmed"
fi

# -------------------------------------------------------------------- do it
say "== 1. backing up the binaries and the system script library"
run mkdir -p "$BACKUP/bin"
run cp -a "$BIN/." "$BACKUP/bin/" || die "could not back up the binaries"
if [ -d "$SYSLIB" ]; then
    run mkdir -p "$BACKUP/syslib"
    run cp -a "$SYSLIB/." "$BACKUP/syslib/" || die "could not back up $SYSLIB"
else
    say "NOTE: no system script library at $SYSLIB; it will not be touched"
fi
[ "$DRY" = 1 ] || STAGE=binaries-backed-up

say "== 2. stopping the stack"
run $STOP_STACK
if [ "$DRY" != 1 ]; then
    wait_stack_down 180 || die "the stack did not stop"
    STAGE=stack-stopped
    stopped=$(sql_off "SELECT count(*) FROM clean_stop" | scalar)
    [ "${stopped:-0}" -ge 1 ] && say "the stop was clean (clean_stop has $stopped row(s))" \
        || say "WARNING: no clean_stop row; the resume may re-run check/enabled"
fi

say "== 3. copying the experiment folder"
BACKUP_EXP=$BACKUP/experiment/$EXP
run mkdir -p "$BACKUP/experiment"
run cp -a "$EXPDIR" "$BACKUP/experiment/" || die "could not copy the experiment folder"
if [ "$DRY" != 1 ]; then
    [ -f "$BACKUP_EXP/experiment.sqlite" ] || die "the copy has no experiment.sqlite"
    say "copied $(du -sh "$BACKUP_EXP" | cut -f1)"
    STAGE=experiment-copied
fi

say "== 4. copying the new scripts into the experiment"
while IFS=$'\t' read -r p old new; do
    run cp -a "$NEWLIB/$p" "$EXPDIR/scripts/$p" || die "could not copy $p"
done < "$BACKUP/hashes.tsv"
if [ "$DRY" != 1 ]; then
    while IFS=$'\t' read -r p old new; do
        now=$(sha256sum "$EXPDIR/scripts/$p" | cut -d' ' -f1)
        [ "$now" = "$new" ] || die "after copying, $p hashes to $now instead of $new"
    done < "$BACKUP/hashes.tsv"
    STAGE=scripts-copied
fi

say "== 5. patching the stored hashes"
if [ "$DRY" = 1 ]; then
    echo "  would update: scripts (${#EXPSCRIPTS[@]} rows), state (run/config/*), members"
else
    while IFS=$'\t' read -r p old new; do
        sql_off "UPDATE scripts SET sha256 = ?1 WHERE path = ?2" \
                --param "\"$new\"" --param "\"$p\"" >>"$LOG" 2>&1 \
            || die "could not update the scripts row for $p"
    done < "$BACKUP/hashes.tsv"
    # These two take their new value from the scripts table, so they must run
    # after it; one statement covers every device.
    sql_off "UPDATE state SET value = json_set(value, '\$.sha256',
                 (SELECT sha256 FROM scripts WHERE scripts.path = json_extract(state.value, '\$.path')))
             WHERE key LIKE 'run/config/%'
               AND (SELECT count(*) FROM scripts
                    WHERE scripts.path = json_extract(state.value, '\$.path')) = 1" >>"$LOG" 2>&1 \
        || die "could not update the state rows"
    sql_off "UPDATE members SET scripts = (
                 SELECT json_group_array(json(json_set(value, '\$.sha256',
                     (SELECT sha256 FROM scripts WHERE scripts.path = json_extract(value, '\$.path')))))
                 FROM json_each(members.scripts))" >>"$LOG" 2>&1 \
        || die "could not update the members rows"

    stale_state=$(sql_off "SELECT count(*) FROM state WHERE key LIKE 'run/config/%'
                           AND json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)" | scalar)
    stale_mem=$(sql_off "SELECT count(*) FROM members m, json_each(m.scripts)
                         WHERE json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)" | scalar)
    say "after the patch: $stale_state stale state rows, $stale_mem stale member entries"
    [ "$stale_state" = 0 ] && [ "$stale_mem" = 0 ] || die "the patch left stale hashes behind"
    while IFS=$'\t' read -r p old new; do
        stored=$(sql_off "SELECT sha256 FROM scripts WHERE path = ?1" --param "\"$p\"" | scalar)
        [ "$stored" = "$new" ] || die "scripts.$p is $stored instead of $new"
    done < "$BACKUP/hashes.tsv"
    say "every stored hash is the hash of the file on disk"
    STAGE=db-patched
fi

say "== 6. moving the new binaries and script library in"
if [ "$DRY" = 1 ]; then
    echo "  would install into $BIN: $BINS"
    echo "  would replace the system script library $SYSLIB from $NEWLIB"
else
    for b in $BINS; do
        cp -a "$NEWBIN/$b" "$BIN/$b.new" || die "could not copy $b"
        mv -f "$BIN/$b.new" "$BIN/$b"    || die "could not move $b into place"
    done
    STAGE=binaries-installed
    say "in place: $("$CTL" --version 2>&1 | head -1)"
    # The running experiment uses its own copy; this is for the next one.
    if [ -d "$SYSLIB" ]; then
        rm -rf "$SYSLIB.old-$TS" && cp -a "$SYSLIB" "$SYSLIB.old-$TS" || die "could not set $SYSLIB aside"
        cp -a "$NEWLIB/." "$SYSLIB/" || die "could not update $SYSLIB"
        rm -rf "$SYSLIB.old-$TS"
        say "system script library updated from $NEWLIB"
    fi
fi

say "== 7. starting the stack"
run $START_STACK
if [ "$DRY" != 1 ]; then
    wait_stack_up 240 || die "the stack did not come up"
    STAGE=stack-started
    say "the stack answers; waiting for the experiment to resume"
    verify_resume 300 || die "the experiment did not resume"
    STAGE=done
    segs=$(sql_live "SELECT count(*) FROM time_base" | scalar)
    [ "$segs" -gt "$SEGMENTS_BEFORE" ] && say "time_base gained a segment ($SEGMENTS_BEFORE -> $segs): a resume, not a new run" \
        || say "NOTE: time_base still has $segs segments"
fi

say "== done"
if [ "$DRY" != 1 ]; then
    while read -r r want t0; do
        say "reactor $r: active [$(active_scripts "$r")] at t_exp $(reactor_t_exp "$r") (was $t0)"
    done < "$BACKUP/pre-state.tsv"
fi
say "backup kept in $BACKUP (bin/, experiment/, hashes.tsv, pre-state.tsv, upgrade.log)"
trap - EXIT
exit 0
