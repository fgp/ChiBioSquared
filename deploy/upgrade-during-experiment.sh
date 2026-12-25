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
# For the development set-up of the device only (the units of deploy/,
# binaries in /root/chibio/bin); never for a package install, whose
# binaries and system scripts in /usr/lib/chibiosq belong to dpkg. Copy it
# to the device together with deploy/env.sh (the list of the binaries), or
# set BINS.
#
# Where an experiment keeps what it knows about its scripts, and what this
# does with each (the system library is replaced; the user's scripts in the
# copy stay as they are; the result is what master's creation of the
# experiment would have written from the new system library and the copy's
# user scripts):
#   <experiment>/scripts/            the copy of both libraries: the system
#                                    scripts replaced by the new library's
#                                    (new ones added), the user scripts kept
#   scripts (table)                  path, sha256 and the declarations
#                                    (info / error) of every file of the
#                                    copy: rewritten for every file, the
#                                    declarations loaded from the new copy by
#                                    the NEW chibio-manager (see describe_copy)
#   members.scripts                  {name, path, sha256} of each member's
#                                    first start: the new hashes
#   state run/config/<script>        {path, sha256} of each reactor's
#                                    scripts (what the resume runs): the new
#                                    hashes
# Not patched: state.meta (the variables' metadata), which the resumed
# reactor rewrites with all of its state (a resume is a new run/generation);
# the events in `records` (history: they name the hashes of their time).
#
# What it does, in order:
#   1. preflight: binaries, scripts (user and system), stored hashes, the
#      new copy staged and its declarations loaded, disk, the running stack
#   2. snapshot what runs now (joined reactors, active scripts, t_exp)
#   3. back up the old binaries and the system script library
#   4. stop the stack (cleanly, so `clean_stop` is written)
#   5. copy the experiment folder (database and its copy of the scripts)
#   6. put the staged copy of the scripts in place of the experiment's
#   7. patch the database (scripts, members, state run/config)
#   8. move the new binaries and the new system script library in
#   9. start the stack and check that the experiment resumed
#
# On any failure from step 4 on: stop the stack, MOVE the modified experiment
# folder aside, COPY the backup back (the backup itself is kept), copy the
# old binaries and the old system library back, start the old stack and
# check that it resumed.
#
# Usage:
#   upgrade-during-experiment.sh --new-bin DIR --new-lib DIR [options]
#     --new-bin DIR      new binaries (BINS: chibio-*, chibioctl)
#     --new-lib DIR      new system script library (the dir that holds std/)
#     --experiment NAME  experiment folder (default: the only one there is)
#     --dry-run          preflight and plan only; change nothing
#     --check            preflight only, then exit
#     --yes              do not ask for confirmation
# Environment, for running this somewhere other than the device:
#   ROOT BIN DATA SYSLIB USERLIB BACKUP_ROOT SOCKET_DIR CONF BINS
#   STOP_STACK START_STACK STACK_RUNNING STACK_PROCS   (commands, a regex)
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)

ROOT=${ROOT:-/root/chibio}
BIN=${BIN:-$ROOT/bin}
# The units' configuration (deploy/chibiosq.default): the data directory and
# the system script library the running stack uses, else the units' defaults.
CONF=${CONF:-/etc/default/chibiosq}
conf_value() { [ -r "$CONF" ] && sed -n "s/^$1=//p" "$CONF" | tail -1 | sed 's/^"\(.*\)"$/\1/'; }
DATA=${DATA:-$(conf_value CHIBIO_DATA_DIR)}
DATA=${DATA:-/var/lib/chibiosq}
SYSLIB=${SYSLIB:-$(conf_value CHIBIO_SYSTEM_SCRIPT_DIR)}
SYSLIB=${SYSLIB:-/usr/lib/chibiosq/scripts}
# The user's library: the supervisor's default (the unit passes no --script-dir).
USERLIB=${USERLIB:-$DATA/scripts}
BACKUP_ROOT=${BACKUP_ROOT:-$ROOT/upgrade}
SOCKET_DIR=${SOCKET_DIR:-/run/chibio}
STOP_STACK=${STOP_STACK:-"systemctl stop chibiosq-web chibiosq"}
START_STACK=${START_STACK:-"systemctl start chibiosq chibiosq-web"}
STACK_RUNNING=${STACK_RUNNING:-"systemctl is-active --quiet chibiosq"}
# Processes that must be gone before the stack counts as stopped: those run
# from $BIN (the supervisor starts its children from its own directory), not
# the stacks other people run from elsewhere.
STACK_PROCS=${STACK_PROCS:-"^$BIN/chibio-"}

# The binaries: what deploy/deploy.sh puts on the device (CHIBIO_STACK_BINS
# in deploy/env.sh, read here without running env.sh).
stack_bins() {
    [ -r "$HERE/env.sh" ] || return 1
    sed -n '/^CHIBIO_STACK_BINS=(/,/)/p' "$HERE/env.sh" | sed 's/^CHIBIO_STACK_BINS=//; s/[()]//g' | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
}
BINS=${BINS:-$(stack_bins)}

NEWBIN= NEWLIB= EXP= DRY=0 CHECK=0 ASSUME_YES=0
while [ $# -gt 0 ]; do
    case "$1" in
        --new-bin) NEWBIN=$2; shift 2 ;;
        --new-lib) NEWLIB=$2; shift 2 ;;
        --experiment) EXP=$2; shift 2 ;;
        --dry-run) DRY=1; shift ;;
        --check) CHECK=1; shift ;;
        --yes) ASSUME_YES=1; shift ;;
        -h|--help) sed -n '2,67p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

TS=$(date +%Y-%m-%dT%H-%M-%S)
BACKUP=$BACKUP_ROOT/$TS
LOG=/dev/null
STAGE=start                 # how far we got; the rollback undoes only that
EXPDIR= BACKUP_EXP= STAGED= DESCRIBE_TMP= DESCRIBE_PIDS=

say() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
die() { echo "[$(date +%H:%M:%S)] FAILED: $*" | tee -a "$LOG" >&2; exit 1; }
run() { if [ "$DRY" = 1 ]; then echo "  would run: $*"; else "$@"; fi; }

# ------------------------------------------------------------------ helpers
ctl()      { "$CTL" --socket-dir "$SOCKET_DIR" "$@"; }
# SQL through the running stack (the manager owns the database) …
sql_live() { ctl db query --experiment "$EXP" "$@"; }
# … and directly, which chibioctl refuses while the stack runs.
sql_off()  { "$CTL" --socket-dir "$SOCKET_DIR" --offline --data-dir "$DATA" db query --experiment "$EXP" "$@"; }
# chibioctl prints a header line and then the rows, tab-separated.
rows()     { tail -n +2 | tr -d '\r'; }
scalar()   { rows | head -1; }
# A JSON string literal of $1 (JSON text without raw control characters).
json_str() { local s=$1; s=${s//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }

slots()         { ctl status 2>/dev/null | awk '$2 ~ /^M[0-9]+$/ { print $2 }'; }
is_joined()     { ctl reactor "$1" status 2>/dev/null | grep -q '^run/joined = true'; }
active_scripts(){ ctl reactor "$1" status 2>/dev/null |
                      sed -n 's|^run/active/\(.*\) = true$|\1|p' | sort | paste -sd, -; }
# The newest experiment time the reactor has recorded for any handler.
reactor_t_exp() { ctl reactor "$1" status 2>/dev/null |
                      sed -n 's|^run/last_run/[^ ]* = ||p' | sort -g | tail -1; }

# The script files of a library root as master finds them
# (chibio_script::library::walk): `.rhai` regular files at most 3 levels
# down, hidden entries skipped, symbolic links not followed.
list_rhai() {
    (cd "$1" && find . -mindepth 1 -maxdepth 3 -name '.*' -prune -o -type f -name '*.rhai' -print) |
        sed 's|^\./||' | LC_ALL=C sort
}
# "path<TAB>sha256" of every script under $1, sorted by path.
hash_tree() {
    local p
    while read -r p; do
        printf '%s\t%s\n' "$p" "$(sha256sum "$1/$p" | cut -d' ' -f1)"
    done < <(list_rhai "$1") | LC_ALL=C sort
}

http_get() {
    if command -v curl >/dev/null; then curl -sf "http://$1$2"
    elif command -v wget >/dev/null; then wget -qO- "http://$1$2"
    else
        local host=${1%:*} port=${1##*:} resp
        exec 3<>"/dev/tcp/$host/$port" || return 1
        printf 'GET %s HTTP/1.0\r\nHost: %s\r\n\r\n' "$2" "$1" >&3
        resp=$(cat <&3); exec 3<&-
        case "$resp" in "HTTP/1."?" 200"*) ;; *) return 1 ;; esac
        printf '%s' "${resp#*$'\r\n\r\n'}"
    fi
}

describe_cleanup() {
    local p
    for p in $DESCRIBE_PIDS; do kill -TERM "$p" 2>/dev/null; done
    for p in $DESCRIBE_PIDS; do wait "$p" 2>/dev/null; done
    DESCRIBE_PIDS=
    [ -n "$DESCRIBE_TMP" ] && rm -rf "$DESCRIBE_TMP"
    DESCRIBE_TMP=
}
# The declarations of every script of the library copy $1, as master's
# creation of an experiment records them (ManagerDb::create, from
# ScriptLibrary::describe): loaded by the NEW chibio-manager with $1 as its
# only library root, so the namespaces a script may refer to are the copy's,
# as at a creation. master has no command that prints them, so this runs
# that manager on a socket directory of its own (no supervisor, an empty data
# root) and asks it through a chibio-web of its own on 127.0.0.1
# (`GET /api/v2/reactors/<any>/library`: the manager's `scripts`, every file
# with `path`, `name` and the ScriptInfo fields), written to $2.
describe_copy() {
    local root=$1 port out _
    DESCRIBE_TMP=$(mktemp -d /tmp/chibio-upg.XXXXXX) || return 1
    mkdir -p "$DESCRIBE_TMP/s" "$DESCRIBE_TMP/data" "$DESCRIBE_TMP/empty"
    port=$((20000 + RANDOM % 20000))
    nice -n 10 "$NEWBIN/chibio-manager" --socket-dir "$DESCRIBE_TMP/s" --data-root "$DESCRIBE_TMP/data" \
        --script-dir "$DESCRIBE_TMP/empty" --system-script-dir "$root" --log-level warn \
        </dev/null >"$DESCRIBE_TMP/manager.log" 2>&1 &
    DESCRIBE_PIDS="$!"
    nice -n 10 "$NEWBIN/chibio-web" --listen "127.0.0.1:$port" --socket-dir "$DESCRIBE_TMP/s" \
        </dev/null >"$DESCRIBE_TMP/web.log" 2>&1 &
    DESCRIBE_PIDS="$DESCRIBE_PIDS $!"
    for _ in $(seq 1 120); do
        out=$(http_get "127.0.0.1:$port" /api/v2/reactors/upgrade/library 2>/dev/null) && [ -n "$out" ] && break
        out=
        sleep 1
    done
    if [ -z "$out" ]; then
        { echo "--- manager:"; tail -20 "$DESCRIBE_TMP/manager.log"; echo "--- web:"; tail -20 "$DESCRIBE_TMP/web.log"; } >>"$LOG"
        describe_cleanup
        return 1
    fi
    describe_cleanup
    printf '%s\n' "$out" > "$2"
}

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
# Replaces directory $2 by a copy of $1 (moved into place whole).
replace_dir() {
    rm -rf "$2.new-$TS" "$2.old-$TS"
    cp -a "$1" "$2.new-$TS" || return 1
    if [ -e "$2" ]; then mv "$2" "$2.old-$TS" || return 1; fi
    mv "$2.new-$TS" "$2" || return 1
    rm -rf "$2.old-$TS"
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

    # Only from a complete copy (a stage after it was made).
    case "$STAGE" in experiment-copied|scripts-copied|db-patched|binaries-installed|stack-started) ;; *) BACKUP_EXP= ;; esac
    if [ -n "$BACKUP_EXP" ] && [ -d "$BACKUP_EXP" ]; then
        aside=$BACKUP_ROOT/failed-$TS
        say "moving the modified experiment folder to $aside/"
        mkdir -p "$aside" && mv "$EXPDIR" "$aside/" || say "WARNING: could not move $EXPDIR aside"
        say "copying the backup of the experiment folder back into place (the backup is kept)"
        cp -a "$BACKUP_EXP" "$EXPDIR" || say "WARNING: could not restore the experiment folder"
        sync
    fi

    if [ -d "$BACKUP/bin" ]; then
        say "copying the old binaries back"
        cp -a "$BACKUP/bin/." "$BIN/" || say "WARNING: could not restore the binaries"
    fi
    if [ -d "$BACKUP/syslib" ]; then
        say "putting the old system script library back"
        replace_dir "$BACKUP/syslib" "$SYSLIB" || say "WARNING: could not restore $SYSLIB"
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

trap 'rc=$?; describe_cleanup; [ $rc -eq 0 ] || { rollback "exit code $rc"; exit $rc; }' EXIT

# ---------------------------------------------------------------- preflight
STAGE=preflight
[ -n "$NEWBIN" ] && [ -n "$NEWLIB" ] || die "--new-bin and --new-lib are required"
[ -d "$NEWBIN" ]     || die "no such directory: $NEWBIN"
[ -d "$NEWLIB/std" ] || die "$NEWLIB has no std/ (pass the directory that holds std/)"
[ -d "$DATA/experiments" ] || die "no such directory: $DATA/experiments (DATA=$DATA)"
[ -n "$BINS" ] || die "no list of binaries: copy deploy/env.sh next to this script, or set BINS"
if [ -d "$SYSLIB" ] && [ "$(cd "$NEWLIB" && pwd -P)" = "$(cd "$SYSLIB" && pwd -P)" ]; then
    die "--new-lib is the installed system library $SYSLIB itself; pass the new library's own directory"
fi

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
[ -d "$EXPDIR/scripts" ] || die "no scripts/ in $EXPDIR"

mkdir -p "$BACKUP" || die "cannot create $BACKUP"
LOG=$BACKUP/upgrade.log
say "experiment: $EXP"
say "data: $DATA; system library: $SYSLIB; user library: $USERLIB"
say "backup dir: $BACKUP"
say "binaries: $BINS"
say "old chibioctl: $("$CTL" --version 2>&1 | head -1)"
say "new chibioctl: $("$NEWBIN/chibioctl" --version 2>&1 | head -1)"

$STACK_RUNNING          || die "the stack is not running; this upgrades a RUNNING stack"
ctl status >/dev/null 2>&1 || die "the stack does not answer on $SOCKET_DIR"

# The experiment's copy holds both libraries (master copies the system
# library and the user's into one scripts/, the system file winning for a
# path in both). A path of the copy that the installed system library has
# is a system script: it is replaced by the new library's. One it does not
# have is a user script: a system-library upgrade does not change it, so it
# stays as the experiment copied it (the user library itself may have
# changed since; the experiment never sees that, as without an upgrade).
# The new library's scripts the copy lacks are added: an experiment created
# now would have them, and a script may refer to them.
declare -A IN_NEW=() IN_OLD=() IN_COPY=()
mapfile -t COPY < <(list_rhai "$EXPDIR/scripts")
mapfile -t NEWSYS < <(list_rhai "$NEWLIB")
[ "${#COPY[@]}" -gt 0 ]   || die "no .rhai files in $EXPDIR/scripts"
[ "${#NEWSYS[@]}" -gt 0 ] || die "no .rhai files in $NEWLIB"
for p in "${NEWSYS[@]}"; do IN_NEW[$p]=1; done
for p in "${COPY[@]}"; do IN_COPY[$p]=1; done
if [ -d "$SYSLIB" ]; then
    while read -r p; do IN_OLD[$p]=1; done < <(list_rhai "$SYSLIB")
else
    say "NOTE: no system script library at $SYSLIB: the new library's paths count as system scripts"
fi
for p in "${COPY[@]}" "${NEWSYS[@]}"; do
    case "$p" in *[!A-Za-z0-9._/-]*) die "script path with unexpected characters: '$p'" ;; esac
done

: > "$BACKUP/scripts.tsv"      # path, kind (system, user, added), old sha256, new sha256
n_sys=0 n_user=0 n_added=0 CHANGED=0
for p in "${COPY[@]}"; do
    old=$(sha256sum "$EXPDIR/scripts/$p" | cut -d' ' -f1)
    if [ -n "${IN_NEW[$p]:-}" ]; then
        if [ -d "$SYSLIB" ] && [ -z "${IN_OLD[$p]:-}" ]; then
            die "the new library adds $p, which is a user script in the experiment's copy (a system file would replace it)"
        fi
        new=$(sha256sum "$NEWLIB/$p" | cut -d' ' -f1)
        kind=system; n_sys=$((n_sys+1))
        [ "$old" = "$new" ] || CHANGED=$((CHANGED+1))
    elif [ -n "${IN_OLD[$p]:-}" ]; then
        die "the new library has no $p, which the installed system library and the experiment's copy have"
    else
        new=$old; kind=user; n_user=$((n_user+1))
    fi
    printf '%s\t%s\t%s\t%s\n' "$p" "$kind" "$old" "$new" >> "$BACKUP/scripts.tsv"
done
for p in "${NEWSYS[@]}"; do
    [ -n "${IN_COPY[$p]:-}" ] && continue
    new=$(sha256sum "$NEWLIB/$p" | cut -d' ' -f1)
    printf '%s\t%s\t%s\t%s\n' "$p" added - "$new" >> "$BACKUP/scripts.tsv"
    n_added=$((n_added+1))
done
say "the experiment's copy: $n_sys system scripts ($CHANGED differ from the new library), $n_user user scripts (kept); $n_added new system scripts to add"
awk -F'\t' '$2 == "user" { print "  user script, kept: " $1 } $2 == "added" { print "  new system script: " $1 }' \
    "$BACKUP/scripts.tsv" | tee -a "$LOG"
[ "$CHANGED" -gt 0 ] || [ "$n_added" -gt 0 ] || say "NOTE: no script differs; only the binaries would change"

# The database must agree with the copy as it is now: the same files, the
# same hashes. If it does not, something else is wrong and this is not the
# tool for it.
stored=$(sql_live "SELECT path, sha256 FROM scripts ORDER BY path" | rows | LC_ALL=C sort) \
    || die "could not read the scripts table"
ondisk=$(hash_tree "$EXPDIR/scripts")
if [ "$stored" != "$ondisk" ]; then
    diff <(echo "$stored") <(echo "$ondisk") | sed 's/^/  /' | tee -a "$LOG"
    die "the scripts table (<) and the experiment's copy (>) disagree: refusing"
fi
say "the database agrees with the experiment's script copy"

# The new copy, staged: the new system library and the copy's user scripts.
STAGED=$BACKUP/new-scripts
mkdir -p "$STAGED" || die "cannot create $STAGED"
while IFS=$'\t' read -r p kind old new; do
    case "$kind" in user) src=$EXPDIR/scripts/$p ;; *) src=$NEWLIB/$p ;; esac
    mkdir -p "$STAGED/$(dirname "$p")" && cp -p "$src" "$STAGED/$p" || die "could not stage $p"
done < "$BACKUP/scripts.tsv"
staged_hashes=$(hash_tree "$STAGED")
[ "$staged_hashes" = "$(cut -f1,4 "$BACKUP/scripts.tsv" | LC_ALL=C sort)" ] || die "the staged copy is not what was planned"

# Its declarations, loaded by the new version (see describe_copy).
say "loading the declarations of the new copy with the new chibio-manager"
describe_copy "$STAGED" "$BACKUP/new-scripts.json" || die "could not load the declarations of the new copy (see $LOG)"
LISTING=$(cat "$BACKUP/new-scripts.json")
case "$LISTING" in '['*']') ;; *) die "the declarations are not a JSON array (see $BACKUP/new-scripts.json)" ;; esac
# chibioctl passes a parameter as one argument (to chibio-manager --offline
# too), and Linux limits one argument to 128 KiB.
[ "${#LISTING}" -lt 120000 ] || die "the declarations (${#LISTING} bytes) are too long for one chibioctl parameter"
for p in "${COPY[@]}" "${NEWSYS[@]}"; do
    case "$LISTING" in *"\"path\":\"$p\""*) ;; *) die "the declarations lack $p" ;; esac
done
n_listed=$(grep -o '"path":"' <<<"$LISTING" | wc -l)
n_staged=$(wc -l < "$BACKUP/scripts.tsv")
[ "$n_listed" = "$n_staged" ] || die "the declarations list $n_listed files, the new copy has $n_staged"
LISTING_PARAM=$(json_str "$LISTING")
HASHES_PARAM="{$(cut -f1,4 "$BACKUP/scripts.tsv" | awk -F'\t' '{ printf "%s\"%s\":\"%s\"", (NR > 1 ? "," : ""), $1, $2 }')}"
# A script a reactor runs (or a member starts with) that does not load in
# the new version would stop the resume: refuse now.
broken=$(sql_live "SELECT json_extract(j.value, '\$.path') || ': ' || json_extract(j.value, '\$.error')
                   FROM json_each(?1) j
                   WHERE json_extract(j.value, '\$.error') IS NOT NULL
                     AND json_extract(j.value, '\$.path') IN (
                         SELECT json_extract(value, '\$.path') FROM state WHERE key LIKE 'run/config/%'
                         UNION SELECT json_extract(e.value, '\$.path') FROM members m, json_each(m.scripts) e)" \
             --param "$LISTING_PARAM" | rows) || die "could not check the declarations against the experiment's scripts"
if [ -n "$broken" ]; then
    sed 's/^/  /' <<<"$broken" | tee -a "$LOG"
    die "scripts the experiment uses do not load in the new version"
fi
n_err=$(grep -o '"error":"' <<<"$LISTING" | wc -l)
say "declarations loaded: $n_listed files; $n_err of them do not load (none the experiment uses)"

TB_BEFORE=$(sql_live "SELECT count(*) FROM time_base" | scalar)
BOOT_ID=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)
say "time_base segments now: $TB_BEFORE"

# Space for the backup: the experiment folder, the binaries, the system
# library and the staged copy, twice over.
need=$(( $(du -sk "$EXPDIR" | cut -f1) + $(du -sk "$BIN" | cut -f1) + $(du -sk "$NEWLIB" | cut -f1) ))
[ -d "$SYSLIB" ] && need=$(( need + $(du -sk "$SYSLIB" | cut -f1) ))
free=$(df -k --output=avail "$BACKUP_ROOT" | tail -1)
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
    run cp -a "$SYSLIB" "$BACKUP/syslib" || die "could not back up $SYSLIB"
else
    say "NOTE: no system script library at $SYSLIB; it will be created from $NEWLIB"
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
    sync
    say "copied $(du -sh "$BACKUP_EXP" | cut -f1)"
    STAGE=experiment-copied
fi

say "== 4. putting the new copy of the scripts in place"
if [ "$DRY" = 1 ]; then
    echo "  would replace $EXPDIR/scripts by $STAGED"
else
    replace_dir "$STAGED" "$EXPDIR/scripts" || die "could not replace $EXPDIR/scripts"
    [ "$(hash_tree "$EXPDIR/scripts")" = "$staged_hashes" ] || die "after the copy, $EXPDIR/scripts is not the staged copy"
    sync
    STAGE=scripts-copied
fi

say "== 5. patching the database"
if [ "$DRY" = 1 ]; then
    echo "  would write: scripts ($n_staged rows: sha256, info/error), members.scripts and state run/config/* (sha256)"
else
    # Every file of the new copy, as ManagerDb::create writes it: the info
    # the ScriptInfo without `path` and `name` (`error` null), or the error.
    sql_off "INSERT INTO scripts (path, sha256, info, error)
             SELECT json_extract(j.value, '\$.path'), h.value,
                    CASE WHEN json_extract(j.value, '\$.error') IS NULL
                         THEN json_remove(j.value, '\$.name', '\$.path') END,
                    json_extract(j.value, '\$.error')
             FROM json_each(?1) j JOIN json_each(?2) h ON h.key = json_extract(j.value, '\$.path')
             WHERE true
             ON CONFLICT (path) DO UPDATE SET sha256 = excluded.sha256, info = excluded.info, error = excluded.error" \
            --param "$LISTING_PARAM" --param "$HASHES_PARAM" >>"$LOG" 2>&1 \
        || die "could not update the scripts table"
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
    sync

    now=$(sql_off "SELECT path, sha256 FROM scripts ORDER BY path" | rows | LC_ALL=C sort)
    [ "$now" = "$staged_hashes" ] || die "the scripts table does not list the new copy's files and hashes"
    undescribed=$(sql_off "SELECT count(*) FROM json_each(?1) j JOIN scripts s ON s.path = json_extract(j.value, '\$.path')
                           WHERE s.error IS NOT json_extract(j.value, '\$.error')
                              OR s.info IS NOT (CASE WHEN json_extract(j.value, '\$.error') IS NULL
                                                     THEN json_remove(j.value, '\$.name', '\$.path') END)" \
                          --param "$LISTING_PARAM" | scalar)
    stale_state=$(sql_off "SELECT count(*) FROM state WHERE key LIKE 'run/config/%'
                           AND json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)" | scalar)
    stale_mem=$(sql_off "SELECT count(*) FROM members m, json_each(m.scripts)
                         WHERE json_extract(value,'\$.sha256') NOT IN (SELECT sha256 FROM scripts)" | scalar)
    say "after the patch: $undescribed rows with old declarations, $stale_state stale state rows, $stale_mem stale member entries"
    [ "$undescribed" = 0 ] && [ "$stale_state" = 0 ] && [ "$stale_mem" = 0 ] || die "the patch left old script records behind"
    say "every script record is that of the file on disk"
    STAGE=db-patched
fi

say "== 6. moving the new binaries and system script library in"
if [ "$DRY" = 1 ]; then
    echo "  would install into $BIN: $BINS"
    echo "  would replace the system script library $SYSLIB by a copy of $NEWLIB"
else
    for b in $BINS; do
        cp -a "$NEWBIN/$b" "$BIN/$b.new" || die "could not copy $b"
        mv -f "$BIN/$b.new" "$BIN/$b"    || die "could not move $b into place"
    done
    STAGE=binaries-installed
    say "in place: $("$CTL" --version 2>&1 | head -1)"
    # The running experiment uses its own copy; this is for the next one.
    replace_dir "$NEWLIB" "$SYSLIB" || die "could not replace $SYSLIB"
    sync
    say "system script library replaced by $NEWLIB"
fi

say "== 7. starting the stack"
run $START_STACK
if [ "$DRY" != 1 ]; then
    wait_stack_up 240 || die "the stack did not come up"
    STAGE=stack-started
    say "the stack answers; waiting for the experiment to resume"
    verify_resume 300 || die "the experiment did not resume"
    STAGE=done
    # master adds a time_base row (a segment) at the first resume of each
    # boot, not of each start: without a reboot there is no new one, and
    # this boot's row is the one the experiment ran on before.
    tb=$(sql_live "SELECT count(*) FROM time_base" | scalar)
    this=$(sql_live "SELECT count(*) FROM time_base WHERE boot_id = ?1" --param "\"$BOOT_ID\"" | scalar)
    if [ "$tb" = "$TB_BEFORE" ] && [ "$this" = 1 ]; then
        say "time_base: still $tb segments, this boot's among them (no new segment without a reboot)"
    else
        say "NOTE: time_base had $TB_BEFORE segments, now $tb; rows of this boot: $this (expected: unchanged, 1)"
    fi
fi

say "== done"
if [ "$DRY" != 1 ]; then
    while read -r r want t0; do
        say "reactor $r: active [$(active_scripts "$r")] at t_exp $(reactor_t_exp "$r") (was $t0)"
    done < "$BACKUP/pre-state.tsv"
fi
say "backup kept in $BACKUP (bin/, syslib/, experiment/, new-scripts/, new-scripts.json, scripts.tsv, pre-state.tsv, upgrade.log)"
trap - EXIT
exit 0
