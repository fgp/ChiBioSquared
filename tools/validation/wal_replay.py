#!/usr/bin/env python3
"""Replay of the experiment database's write pattern, to compare commit
cadences and writer layouts by the WAL frames (pages) they write.

Uses the real schema (extracted from crates/chibio-datalogger/src/db/
schema.rs), four reactors at about the standard scripts' rate (23 handler
runs per minute per reactor, one record each, ~9 values per sample, one in
ten records an event), a 1.3 KB checkpoint blob per reactor every 60 s, and
a PASSIVE WAL checkpoint every 15 min. After a warm-up of 2 h it measures
1 h: WAL frames written, and the distinct pages the WAL checkpoints copy
into the database file.

    wal_replay.py [--one-writer] [--page-size 4096] INTERVAL...

INTERVAL is the commit interval in seconds (a commit only if something is
waiting); 0 commits every handler run at once. --one-writer commits all
reactors in one transaction per interval (the datalogger, today), else
each reactor commits on its own connection at its own phase (the earlier
layout).

Runs on the development host (python3, sqlite3); the numbers are pages, not
eMMC bytes. Calibration: at 60 s and separate writers it gives about 956
pages per reactor-hour, docs/design.md 7.3 has 915 from the earlier replay.
"""
import argparse
import json
import os
import random
import re
import sqlite3
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SCHEMA_RS = os.path.join(ROOT, "crates/chibio-datalogger/src/db/schema.rs")
NDEV = 4
NVARS = 40
# (period s, values per sample): 2 + 2 + 1 + 12 + 6 = 23 runs per minute.
HANDLERS = [(30, 10), (30, 10), (60, 12), (5, 7), (10, 8)]
CKPT_EVERY = 60.0
WAL_CKPT_EVERY = 900.0


def schema():
    src = open(SCHEMA_RS).read()
    return re.search(r'pub const SCHEMA: &str = r#"(.*?)"#;', src, re.S).group(1)


def run(interval, one_writer, page_size, warm_h=2, meas_h=1, seed=1):
    d = tempfile.mkdtemp(prefix="wal_replay_")
    p = os.path.join(d, "experiment.sqlite")
    frame = page_size + 24
    c = sqlite3.connect(p, isolation_level=None)
    c.execute(f"PRAGMA page_size={page_size}")
    c.executescript(schema())
    c.execute("PRAGMA journal_mode=WAL")
    c.execute("PRAGMA wal_autocheckpoint=0")
    c.execute("INSERT INTO experiment VALUES (1,'f','n',0,'synced',NULL,'',NULL)")
    for dev in range(NDEV):
        c.execute("INSERT INTO devices (dev,device_id,joined_at) VALUES (?,?,0)", (dev + 1, f"D{dev}"))
    for i in range(NVARS):
        c.execute("INSERT INTO variables VALUES (?,?,?)", (i + 1, f"s{i // 8}.v{i}", "float"))
    conns = []
    for _ in range(1 if one_writer else NDEV):
        k = sqlite3.connect(p, isolation_level=None)
        for pr in ("wal_autocheckpoint=0", "synchronous=NORMAL", "busy_timeout=5000"):
            k.execute(f"PRAGMA {pr}")
        conns.append(k)

    rnd = random.Random(seed)
    total = (warm_h + meas_h) * 3600
    tstart = warm_h * 3600
    runs = []
    for dev in range(NDEV):
        for per, nv in HANDLERS:
            t = rnd.uniform(0, per)
            while t < total:
                runs.append((t + rnd.uniform(0, 0.3), dev, nv))
                t += per
    runs.sort()

    seq = [0] * NDEV
    pend = [[] for _ in range(NDEV)]
    lastck = [-CKPT_EVERY] * NDEV
    st = dict(frames=0, commits=0, pages=0)
    next_wal = WAL_CKPT_EVERY

    def write(k, dev, t):
        for s, nv, ev, tt in pend[dev]:
            if ev:
                k.execute("INSERT INTO records VALUES (?,?,1,?,?,0,0,NULL,'s3','script_log',?)",
                          (dev + 1, s, int(tt * 1000), tt, json.dumps({"msg": "x" * 150})))
            else:
                k.execute("INSERT INTO records VALUES (?,?,0,?,?,0,0,NULL,'s1',NULL,NULL)",
                          (dev + 1, s, int(tt * 1000), tt))
                for v in rnd.sample(range(1, NVARS + 1), nv):
                    k.execute("INSERT INTO sample_values VALUES (?,?,?,?)", (dev + 1, s, v, rnd.random() * 100))
        if pend[dev]:
            k.execute("INSERT INTO segments (dev,segment,tentative) VALUES (?,0,0) ON CONFLICT (dev,segment) "
                      "DO UPDATE SET tentative=max(tentative,excluded.tentative)", (dev + 1,))
        if t - lastck[dev] >= CKPT_EVERY:
            lastck[dev] = t
            k.execute("INSERT INTO checkpoints VALUES (?,?,?,?) ON CONFLICT(dev) DO UPDATE SET "
                      "written_at=excluded.written_at,last_record_seq=excluded.last_record_seq,data=excluded.data",
                      (dev + 1, int(t * 1000), seq[dev], os.urandom(1300)))
        pend[dev].clear()

    def commit(devs, t):
        devs = [x for x in devs if pend[x] or t - lastck[x] >= CKPT_EVERY]
        if not devs:
            return
        k = conns[0] if one_writer else conns[devs[0]]
        k.execute("BEGIN IMMEDIATE")
        for dev in devs:
            write(k, dev, t)
        k.execute("COMMIT")
        if t >= tstart:
            st["commits"] += 1

    def wal_checkpoint(t):
        _, log, _ = c.execute("PRAGMA wal_checkpoint(PASSIVE)").fetchone()
        if t > tstart:
            st["frames"] += log
            w = open(p + "-wal", "rb").read()
            st["pages"] += len({int.from_bytes(w[32 + f * frame:36 + f * frame], "big") for f in range(log)})

    def produce(upto):
        nonlocal i
        while i < len(runs) and runs[i][0] < upto:
            t, dev, nv = runs[i]
            seq[dev] += 1
            pend[dev].append((seq[dev], nv, rnd.random() < 0.1, t))
            i += 1

    i = 0
    if interval == 0:
        for t, dev, nv in runs:
            while t >= next_wal:
                wal_checkpoint(next_wal)
                next_wal += WAL_CKPT_EVERY
            seq[dev] += 1
            pend[dev].append((seq[dev], nv, rnd.random() < 0.1, t))
            commit([dev], t)
    elif one_writer:
        n = 1
        while n * interval <= total:
            tk = n * interval
            produce(tk)
            while tk >= next_wal:
                wal_checkpoint(next_wal)
                next_wal += WAL_CKPT_EVERY
            commit(list(range(NDEV)), tk)
            n += 1
    else:
        phase = [rnd.uniform(0, interval) for _ in range(NDEV)]
        ticks = sorted((phase[dev] + n * interval, dev) for dev in range(NDEV) for n in range(int(total / interval) + 1))
        for tk, dev in ticks:
            produce(tk)
            while tk >= next_wal:
                wal_checkpoint(next_wal)
                next_wal += WAL_CKPT_EVERY
            commit([dev], tk)
    wal_checkpoint(total + 1)
    for k in conns:
        k.close()
    c.close()
    for s in ("", "-wal", "-shm"):
        if os.path.exists(p + s):
            os.remove(p + s)
    os.rmdir(d)
    return {
        "interval_s": interval,
        "one_writer": one_writer,
        "page_size": page_size,
        "commits_per_h": st["commits"] / meas_h,
        "wal_frames_per_h": st["frames"] / meas_h,
        "pages_per_commit": round(st["frames"] / max(st["commits"], 1), 1),
        "wal_kb_per_s": round(st["frames"] * frame / 1024 / (meas_h * 3600), 2),
        "db_pages_per_h": st["pages"] / meas_h,
    }


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--one-writer", action="store_true")
    ap.add_argument("--page-size", type=int, default=4096)
    ap.add_argument("intervals", type=float, nargs="+")
    a = ap.parse_args()
    for iv in a.intervals:
        print(json.dumps(run(iv, a.one_writer, a.page_size)), flush=True)
