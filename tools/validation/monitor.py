#!/usr/bin/env python3
"""Independent heater watchdog for device validation runs (runs ON the device).

Every 15 s: read IR/internal/external of the given slots through the HAL
(`chibioctl hal temps`) and the heater output (`chibioctl hal devices`).
ABORT -- `systemctl stop chibiosq` (the supervisor stops the reactors,
then the HAL: all-off, watchdog stop), also SIGTERM to a hand-started
supervisor, and if a chibio-hal process is still alive after 150 s, SIGKILL it
(the watchdog lapses: the reactors lose power) -- when
  * an IR temperature exceeds LIMIT (env CHIBIO_MONITOR_LIMIT, default 33 C
    for a 30 C target; at most 36 C),
  * an IR temperature is implausible (< 5 or > 80 C),
  * a slot's IR reading is missing 3 times in a row while a chibio-hal process
    exists (a dead HAL means no watchdog, i.e. no power: that is safe).
Stops by itself after <hours> or when /tmp/chibio-monitor.stop exists.

usage: monitor.py <chibioctl> <socket-dir> <hours> <slot>...
"""
import json, os, subprocess, sys, time

CTL, SOCK, HOURS, SLOTS = sys.argv[1], sys.argv[2], float(sys.argv[3]), sys.argv[4:]
LIMIT = min(float(os.environ.get("CHIBIO_MONITOR_LIMIT", "33")), 36.0)
STOPFILE = "/tmp/chibio-monitor.stop"
BASE = [CTL, "--socket-dir", SOCK, "--json"]


def log(msg):
    print(time.strftime("%Y-%m-%dT%H:%M:%S ") + msg, flush=True)


def ctl(*a):
    return json.loads(subprocess.check_output(BASE + list(a), timeout=30, stderr=subprocess.STDOUT))


def hal_alive():
    return subprocess.call(["pgrep", "-x", "chibio-hal"], stdout=subprocess.DEVNULL) == 0


def abort(why):
    log("ABORT: " + why)
    subprocess.call(["systemctl", "stop", "chibiosq"], timeout=200)
    subprocess.call(["pkill", "-TERM", "-x", "chibio-supervis"])  # a hand-started stack
    t = time.time()
    while time.time() - t < 150 and hal_alive():
        time.sleep(2)
    if hal_alive():
        log("HAL still alive after 150 s: SIGKILL (watchdog lapses, reactors lose power)")
        subprocess.call(["pkill", "-KILL", "-x", "chibio-hal"])
    log("abort done")
    sys.exit(2)


missing = dict((s, 0) for s in SLOTS)
end = time.time() + HOURS * 3600
log("monitor start: slots=%s limit=%.1f hours=%.1f" % (SLOTS, LIMIT, HOURS))
while time.time() < end and not os.path.exists(STOPFILE):
    try:
        devs = dict((d["slot"], d) for d in ctl("hal", "devices"))
    except Exception as e:
        devs = {}
        log("devices failed: %s" % str(e).strip()[:200])
    for s in SLOTS:
        try:
            t = ctl("hal", "temps", s)
        except Exception as e:
            t = {}
            log("%s temps failed: %s" % (s, str(e).strip()[:200]))
        ir = t.get("ir")
        heat = stir = 0.0
        for o in devs.get(s, {}).get("outputs", []):
            if o.get("output") == "HEAT":
                heat = o.get("level", 0.0)
            if o.get("output") == "STIR":
                stir = o.get("level", 0.0)
        log("%s ir=%s int=%s ext=%s heat=%.3f stir=%.2f" % (
            s, None if ir is None else round(ir, 2), t.get("internal"), t.get("external"), heat, stir))
        if ir is None:
            if hal_alive():
                missing[s] += 1
            if missing[s] >= 3:
                abort("%s: IR missing 3 times while the HAL runs" % s)
        else:
            missing[s] = 0
            if ir > LIMIT:
                abort("%s: IR %.2f > %.1f" % (s, ir, LIMIT))
            if ir < 5 or ir > 80:
                abort("%s: IR implausible %.2f" % (s, ir))
    time.sleep(15)
log("monitor done")
