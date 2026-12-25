#!/usr/bin/env bash
# Device fault campaign (docs/FAULT-TEST-PLAN.md §6.3): cross-builds,
# deploys to /root/chibio/dev/<branch>/, makes sure `strace` is available
# (the one-time install of §4.2, only with --install-strace), checks the
# device is free, runs the chosen set(s) with chibio-fault-campaign (which
# starts and stops a fresh stack for every scenario) and fetches the report.
# Always cleans up.
#
#   deploy/fault-campaign.sh --set device-h0[,device-h2,device-h1] [options]
#   deploy/fault-campaign.sh --set device-sim --dry-run     # print only
#
# Options:
#   --set LIST          device-sim | device-h0 | device-h2 | device-h1 (comma
#                       separated; device-sim cannot be mixed with the others:
#                       it runs the stack on --backend sim)
#   --slots LIST        the slots of all connected reactors, e.g. M0,M2 (required
#                       for the hardware sets)
#   --dry-run           print everything this script would do (and the remote
#                       scripts it would run); run nothing, touch nothing
#   --plan-only         run the campaign runner in its own dry-run mode (it
#                       validates and prints every strace step, attaches
#                       nothing, signals nothing) against a stack this
#                       script starts
#   --install-strace    allow the one-time strace install of plan §4.2
#   --no-build          use the binaries already built
#   --only STR          only scenarios whose name contains STR
#   --out DIR           where to put the fetched report (default ./fault-campaign-<ts>)
#   --cleanup           only run the clean-up (stop campaign, stack) and exit
#   --branch NAME       device directory name (default: the current branch)
#   --detach            start the runner on the device with setsid nohup and
#                       return at once (it survives this ssh session); prints
#                       the report timestamp. Poll with --status TS, finish
#                       with --collect TS
#   --status TS         show the progress of a detached run
#   --collect TS        clean up after a detached run (stops it if it still
#                       runs) and fetch its report
#
# Environment: CHIBIO_HOST (default chibio), CHIBIO_DEVICE_DIR (see deploy/env.sh).
#
# Safety (CLAUDE.md, the deploy-and-run-on-device skill, plan §5): everything
# lives under /root/chibio/dev/<branch>/ and /tmp (the strace install is the
# one exception the user permitted, see install_strace_remote); the legacy
# service is stopped and left stopped; the HAL takes /tmp/chibio-hw.lock
# itself (so this script only checks that it is free, and never wraps the HAL
# in flock); nothing is rebooted. There is no separate watchdog process: the backstops
# are the HAL's own over-temperature interlock (70 degC),
# the heater TTL and the hardware watchdog (plan §5).
#
# Sourcing this file only defines the functions.

set -euo pipefail

FC_SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fc_usage() {
    sed -n '2,/^# Sourcing/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' | head -n -1
}

# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------

DRY=0

say() { printf '%s\n' "$*" >&2; }

# Runs a local command, or prints it in dry-run mode.
run() {
    if [ "$DRY" = 1 ]; then printf '+ %s\n' "$*" >&2; else "$@"; fi
}

# Runs the script on stdin on the device: `remote NAME ARG...`. In dry-run
# mode prints the script instead.
remote() {
    local name="$1"; shift
    if [ "$DRY" = 1 ]; then
        printf -- '---- would run on %s: %s %s\n' "$CHIBIO_HOST" "$name" "$*" >&2
        sed 's/^/  | /' >&2
        printf -- '----\n' >&2
        cat >/dev/null
    else
        ssh "$CHIBIO_HOST" bash -s -- "$@"
    fi
}

fc_check_dest() {
    case "$1" in
        /root/chibio/*) ;;
        *) say "refusing to use a directory outside /root/chibio: $1"; exit 2 ;;
    esac
}

# Sets: validates, and tells whether they are the sim set.
fc_check_sets() {
    local s have_sim=0 have_real=0 IFS=,
    for s in $1; do
        case "$s" in
            device-sim) have_sim=1 ;;
            device-h0|device-h1|device-h2) have_real=1 ;;
            *) say "unknown set '$s'"; exit 2 ;;
        esac
    done
    if [ "$have_sim" = 1 ] && [ "$have_real" = 1 ]; then
        say "device-sim runs the stack on --backend sim: run it separately from the hardware sets"
        exit 2
    fi
    [ "$have_sim" = 1 ] && echo sim || echo real
}

# ---------------------------------------------------------------------------
# stages
# ---------------------------------------------------------------------------

stage_build() {
    say "== build (armv7, release)"
    run "$FC_SCRIPT_DIR/build.sh"
}

stage_deploy() {
    say "== deploy to $CHIBIO_HOST:$DEST"
    fc_check_dest "$DEST"
    run ssh "$CHIBIO_HOST" "mkdir -p '$DEST/bin' '$DEST/run' '$DEST/logs' '$DEST/report' '$DEST/data'"
    # The stack binaries (the common deploy script), then the campaign tools.
    run "$FC_SCRIPT_DIR/deploy.sh" --no-build --dest "$DEST/bin"
    local out="${CARGO_TARGET_DIR:-$CHIBIO_ROOT/target}/$CHIBIO_TARGET/release" f files=()
    for f in chibio-fault-campaign chibio-ioctl-probe; do
        if [ "$DRY" = 1 ] || [ -f "$out/$f" ]; then files+=("$out/$f"); else say "missing $out/$f (build first)"; exit 1; fi
    done
    run scp -q "${files[@]}" "$CHIBIO_HOST:$DEST/bin/"
    # The script library for the reactors.
    if [ "$DRY" = 1 ]; then
        echo "+ tar -C $CHIBIO_ROOT -cf - scripts | ssh $CHIBIO_HOST 'tar -C $DEST -xf -'" >&2
    else
        tar -C "$CHIBIO_ROOT" -cf - scripts | ssh "$CHIBIO_HOST" "tar -C '$DEST' -xf -"
    fi
}

# Checks that the device is free: legacy service stopped, no other stack, the
# hardware lock free (real backend only: the sim needs no lock).
stage_remote_preflight() {
    say "== device pre-flight ($MODE)"
    remote preflight "$MODE" "$DEST" "$SOCK" <<'EOF'
set -u
MODE=$1; D=$2; S=$3
echo "host: $(hostname) $(date -Is)"
# The legacy service is stopped at the start of the work and left stopped (skill, section 5).
if systemctl is-active --quiet chibio-legacy; then echo "stopping the legacy service (chibio-legacy)"; systemctl stop chibio-legacy; fi
if systemctl is-active --quiet chibiosq; then echo "STOP: chibiosq (the package's units: the user's experiments) is active; ask the user first"; exit 20; fi
if systemctl is-active --quiet chibiosq-dev; then echo "STOP: chibiosq-dev is active; stop it first"; exit 20; fi
# A running chibio-web (it never touches the bus) is left alone.
others=$(pgrep -a 'chibio-|app.py|gunicorn' | grep -v "$D/bin/chibio-fault" | grep -v ' [^ ]*/chibio-web ' || true)
if [ -n "$others" ]; then echo "STOP: other chibio processes are running:"; echo "$others"; exit 21; fi
if [ -e "$S/hal.sock" ]; then echo "STOP: $S/hal.sock exists (a stale or foreign stack)"; exit 22; fi
if [ "$MODE" = real ]; then
    # The HAL takes the lock itself; here we only look.
    if ! flock -n /tmp/chibio-hw.lock true; then echo "STOP: /tmp/chibio-hw.lock is held (another agent uses the hardware)"; exit 23; fi
    echo "hardware lock is free"
fi
rm -f "$D"/run/*.pid
echo "ok"
EOF
}

# The one-time strace install of plan §4.2, steps 1-6. Only with
# --install-strace; otherwise only checks, and stops if strace is missing.
stage_strace() {
    if [ "$MODE" = sim ]; then return 0; fi
    say "== strace prerequisite (install allowed: $INSTALL_STRACE)"
    remote strace-prerequisite "$INSTALL_STRACE" <<'EOF'
set -u
ALLOW=$1
echo "== 1. disk"
df -h /
du -sh /var/cache/apt /var/lib/apt/lists 2>/dev/null
avail=$(df -Pm / | awk 'NR==2{print $4}')
used_before=$(df -Pk / | awk 'NR==2{print $3}')
lists_before=$(du -sk /var/lib/apt/lists 2>/dev/null | cut -f1)
if [ "$avail" -lt 100 ]; then echo "STOP: only $avail MB free on /; need at least 100 MB. Report to the user."; exit 30; fi
echo "== 2. is strace installed?"
if command -v strace >/dev/null 2>&1; then
    strace -V | head -1
    echo "present: skipping the install (steps 3-4)"
else
    if [ "$ALLOW" != 1 ]; then
        echo "STOP: strace is not installed. The one-time install is permitted by the user (plan 4.2); rerun with --install-strace."
        exit 31
    fi
    echo "== 3. apt-get install (without update first)"
    if ! apt-get install -y --no-install-recommends strace; then
        echo "install failed; running 'apt-get update' once"
        upd=$(apt-get update 2>&1) && upd_ok=1 || upd_ok=0
        echo "$upd" | tail -15
        if [ "$upd_ok" != 1 ] || echo "$upd" | grep -Eq '^(Err:|E: )|Could not resolve|Failed to fetch|404 +Not Found'; then
            echo "STOP AND ASK: the package sources are unreachable (Debian 10 is archived)."
            echo "Editing /etc/apt/sources.list is a separate change that needs the user's own permission. Not touching it."
            exit 32
        fi
        apt-get install -y --no-install-recommends strace || { echo "STOP: install failed after update"; exit 33; }
    fi
    echo "== 4. apt-get clean, disk again"
    apt-get clean
    df -h /
    used_after=$(df -Pk / | awk 'NR==2{print $3}')
    lists_after=$(du -sk /var/lib/apt/lists 2>/dev/null | cut -f1)
    echo "disk delta on /: $((used_after - used_before)) kB used; apt lists: $((lists_after - lists_before)) kB"
fi
echo "== 5. version (inject needs >= 4.16, delay_enter >= 4.22)"
v=$(strace -V | head -1 | awk '{print $NF}')
echo "strace $v"
if [ "$(printf '%s\n4.22\n' "$v" | sort -V | head -1)" != "4.22" ]; then echo "STOP: strace $v is older than 4.22"; exit 34; fi
echo "== 6. ptrace_scope"
cat /proc/sys/kernel/yama/ptrace_scope 2>/dev/null || echo "(no yama)"
echo ok
EOF
}

# Starts the stack (ad hoc, as the skill's section 7).
stage_start() {
    say "== start stack"
    local backend_args
    if [ "$MODE" = sim ]; then
        backend_args="--backend sim --sim-nominal-latency --sim-watchdog-powers-reactors"
    else
        backend_args="--backend real"
    fi
    remote start "$DEST" "$SOCK" "$backend_args" <<'EOF'
set -eu
D=$1; S=$2; shift 2; BACKEND="$*"   # ssh splits the arguments into words
mkdir -p "$S" "$D/run" "$D/logs"
nohup setsid "$D/bin/chibio-supervisor" $BACKEND --socket-dir "$S" --data-dir "$D/data" --script-dir "$D/scripts" \
    > "$D/logs/supervisor.log" 2>&1 < /dev/null &
echo $! > "$D/run/supervisor.pid"
for i in $(seq 1 120); do [ -S "$S/hal.sock" ] && break; sleep 1; done
[ -S "$S/hal.sock" ] || { echo "STOP: the HAL did not come up in 120 s"; tail -20 "$D/logs/supervisor.log"; exit 40; }
echo "HAL socket is up"
EOF
}

# Starts the runner detached on the device (setsid nohup): it survives the
# ssh session. The runner cleans up its own stack per scenario; the final
# clean-up is --collect.
stage_campaign_detached() {
    say "== campaign (detached): $SETS ($CAMPAIGN_MODE), report $DEST/report/$TS"
    local only="${ONLY:-}"
    remote campaign-detached "$DEST" "$SOCK" "$SETS" "$CAMPAIGN_MODE" "$TS" "${only:--}" "$SLOTS" <<'EOF'
set -u
D=$1; S=$2; SETS=$3; M=$4; TS=$5; ONLY=""; SLOTS=""
[ "$6" != - ] && ONLY="--only $6"
[ -n "${7:-}" ] && SLOTS="--slots $7"
mkdir -p "$D/report/$TS" "$D/run"
# shellcheck disable=SC2086
setsid nohup "$D/bin/chibio-fault-campaign" --set "$SETS" --$M --socket-dir "$S" --report-dir "$D/report/$TS" \
    --bin-dir "$D/bin" --script-dir "$D/scripts" $ONLY $SLOTS \
    > "$D/report/$TS/campaign.stdout" 2> "$D/report/$TS/campaign.stderr" < /dev/null &
echo $! > "$D/run/campaign.pid"
echo "started campaign pid $! (report $D/report/$TS)"
EOF
    echo "$TS"
}

# Progress of a detached run: running or not, results so far, the last lines.
stage_status() {
    remote status "$DEST" "$TS" <<'EOF'
set -u
D=$1; TS=$2
pid=$(cat "$D/run/campaign.pid" 2>/dev/null || true)
if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then echo "running (pid $pid)"; else echo "not running"; fi
grep -E '^[a-z0-9-]+ +[A-Z][a-z]+' "$D/report/$TS/campaign.stderr" 2>/dev/null | awk '{print $2}' | sort | uniq -c
tail -2 "$D/report/$TS/campaign.stderr" 2>/dev/null | cut -c1-200
EOF
}

stage_campaign() {
    say "== campaign: $SETS ($CAMPAIGN_MODE)"
    # ssh joins the arguments into one command line: pass the value alone.
    local only="${ONLY:-}"
    remote campaign "$DEST" "$SOCK" "$SETS" "$CAMPAIGN_MODE" "$TS" "${only:--}" "$SLOTS" <<'EOF'
set -u
D=$1; S=$2; SETS=$3; M=$4; TS=$5; ONLY=""; SLOTS=""
[ "$6" != - ] && ONLY="--only $6"
[ -n "${7:-}" ] && SLOTS="--slots $7"
mkdir -p "$D/report/$TS"
# --execute: the runner starts a stack per scenario from $D/bin (sockets in /tmp/cbtk*,
# data and logs under the report directory); --dry-run: it plans against the stack in $S.
# shellcheck disable=SC2086
"$D/bin/chibio-fault-campaign" --set "$SETS" --$M --socket-dir "$S" --report-dir "$D/report/$TS" \
    --bin-dir "$D/bin" --script-dir "$D/scripts" $ONLY $SLOTS \
    > "$D/report/$TS/campaign.stdout" 2> "$D/report/$TS/campaign.stderr" &
echo $! > "$D/run/campaign.pid"
wait $!
rc=$?
echo "campaign exit status $rc (0 passed, 1 failures, 2 refused)"
tail -5 "$D/report/$TS/campaign.stderr"
exit $rc
EOF
}

# Always runs: campaign, then stack; verifies the device is idle.
stage_cleanup() {
    say "== clean-up"
    remote cleanup "$DEST" "$SOCK" <<'EOF'
set -u
D=$1; S=$2
stop() { # name, signal
    local pid; pid=$(cat "$D/run/$1.pid" 2>/dev/null || true)
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && { echo "stopping $1 ($pid)"; kill "-$2" "$pid" 2>/dev/null; return 0; }
    return 1
}
stop campaign TERM && sleep 1
# The supervisor shuts the HAL down: all-off, watchdog stop (the safe state).
if stop supervisor TERM; then
    pid=$(cat "$D/run/supervisor.pid")
    for i in $(seq 1 70); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
    if kill -0 "$pid" 2>/dev/null; then echo "supervisor did not stop in 70 s: SIGKILL (reactors, HAL: the watchdog cuts power)"; fi
fi
# Whatever is still running of our stacks goes now, in the stack's stop order.
for n in chibio-supervisor chibio-web chibio-manager chibio-reactor chibio-datalogger chibio-hal; do pkill -KILL -f "^$D/bin/$n " 2>/dev/null || true; done
sleep 1
pkill -TERM -x strace 2>/dev/null || true
left=$(pgrep -af "^$D/bin/chibio-|strace" || true)
if [ -n "$left" ]; then echo "STILL RUNNING:"; echo "$left"; fi
systemctl is-active --quiet chibio-legacy && echo "WARNING: the legacy service is active" || echo "legacy chibio service: stopped"
rm -f "$D"/run/*.pid
[ -z "$left" ]
EOF
}

stage_fetch() {
    say "== fetch the report to $OUT"
    if [ "$DRY" = 1 ]; then
        echo "+ scp -r $CHIBIO_HOST:$DEST/report/$TS $OUT; scp -r $CHIBIO_HOST:$DEST/logs $OUT/logs" >&2
        return 0
    fi
    mkdir -p "$OUT"
    scp -qr "$CHIBIO_HOST:$DEST/report/$TS/." "$OUT/" || true
    scp -qr "$CHIBIO_HOST:$DEST/logs" "$OUT/logs" || true
    echo "report: $OUT/fault-report.md" >&2
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

fc_main() {
    local sets="" no_build=0 only="" out="" cleanup_only=0 plan_only=0 branch="" detach=0 status_ts="" collect_ts=""
    INSTALL_STRACE=0
    SLOTS=""
    while [ $# -gt 0 ]; do
        case "$1" in
            --set) sets="$2"; shift ;;
            --slots) SLOTS="$2"; shift ;;
            --dry-run) DRY=1 ;;
            --plan-only) plan_only=1 ;;
            --install-strace) INSTALL_STRACE=1 ;;
            --no-build) no_build=1 ;;
            --only) only="$2"; shift ;;
            --out) out="$2"; shift ;;
            --cleanup) cleanup_only=1 ;;
            --branch) branch="$2"; shift ;;
            --detach) detach=1 ;;
            --status) status_ts="$2"; shift ;;
            --collect) collect_ts="$2"; shift ;;
            -h|--help) fc_usage; exit 0 ;;
            *) say "unknown option: $1"; fc_usage >&2; exit 2 ;;
        esac
        shift
    done

    # shellcheck source=deploy/env.sh
    source "$FC_SCRIPT_DIR/env.sh"
    if [ -n "$branch" ]; then CHIBIO_DEVICE_DIR="/root/chibio/dev/$branch"; fi
    DEST="$CHIBIO_DEVICE_DIR"
    fc_check_dest "$DEST"
    SOCK="/tmp/chibio-ft"
    TS="$(date +%Y%m%d-%H%M%S)"
    ONLY="$only"
    OUT="${out:-$PWD/fault-campaign-$TS}"

    if [ -n "$status_ts" ]; then TS="$status_ts"; stage_status; return 0; fi
    if [ -n "$collect_ts" ]; then
        TS="$collect_ts"; OUT="${out:-$PWD/fault-campaign-$TS}"
        local crc=0
        stage_cleanup || crc=$?
        stage_fetch || true
        return "$crc"
    fi
    if [ "$cleanup_only" = 1 ]; then
        MODE=real
        stage_cleanup
        return $?
    fi
    [ -n "$sets" ] || { say "--set is required"; fc_usage >&2; exit 2; }
    SETS="$sets"
    MODE="$(fc_check_sets "$sets")"
    if [ "$MODE" = real ] && [ -z "$SLOTS" ]; then say "--slots is required for the hardware sets (all connected reactors)"; exit 2; fi
    CAMPAIGN_MODE=execute
    [ "$plan_only" = 1 ] && CAMPAIGN_MODE=dry-run

    say "campaign: sets=$SETS mode=$MODE runner=$CAMPAIGN_MODE host=$CHIBIO_HOST dest=$DEST"
    [ "$DRY" = 1 ] && say "(dry run of this script: nothing is built, copied or run)"

    [ "$no_build" = 1 ] || stage_build
    stage_deploy
    stage_remote_preflight
    stage_strace

    if [ "$detach" = 1 ]; then
        [ "$CAMPAIGN_MODE" = execute ] || { say "--detach needs the runner's --execute mode"; exit 2; }
        stage_campaign_detached
        return 0
    fi

    # From here on, always clean up and fetch, whatever happens.
    local rc=0
    if [ "$DRY" != 1 ]; then trap 'stage_cleanup || true' EXIT; fi
    if [ "$CAMPAIGN_MODE" = dry-run ]; then stage_start || rc=$?; fi
    if [ "$rc" = 0 ]; then stage_campaign || rc=$?; fi
    if [ "$DRY" = 1 ]; then
        stage_cleanup
    else
        trap - EXIT
        stage_cleanup || { say "clean-up reported problems"; [ "$rc" = 0 ] && rc=1; }
    fi
    stage_fetch || true
    say "done (status $rc; 0 passed, 1 failures, 2 refused, others: set-up or clean-up problems)"
    return "$rc"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    fc_main "$@"
fi
