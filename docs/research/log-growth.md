# Can the logs fill the device's flash?

Read-only survey of the device (`chibio`, 2026-12-14, Debian 10, systemd 241,
rsyslog 8.1901) and the code at 3cf636c. Nothing on the device was changed.

## Summary

- **journald is not the problem.** It is volatile (RAM, `/run/log/journal`)
  and capped at about 4.9 MB. It writes nothing to flash.
- **rsyslog is.** It copies every journal line to `/var/log` on the flash,
  and every line of our services twice (`syslog` and `daemon.log`). The files
  are rotated by time only (daily or weekly), with no size cap. A log flood
  can fill the free 1.2 GB in a few hours.
- **A healthy stack logs very little.** A fault-heavy simulated day with
  8 reactors logged 9 100 lines (1.5 MB). Today the biggest writer to
  `/var/log` is the agents' ssh logins, not our stack.

## 1. journald

| | Value on the device |
|---|---|
| Storage | `Storage=auto` (default), no `/var/log/journal` → **volatile**, in `/run/log/journal` (tmpfs, 49 MB) |
| `journald.conf` | only `SystemMaxUse=8M` set. It has no effect, because it only applies to a persistent journal. No drop-ins exist. |
| Runtime cap | `RuntimeMaxUse` default = 10 % of `/run` ≈ **4.9 MB** (`RuntimeKeepFree` 15 %) |
| Current use | 4.8 MB. This holds about 6.4 h of history (17:41 to 00:03), mostly ssh-session noise. |
| Rate limit | default `RateLimitIntervalSec=30s`, `RateLimitBurst=10000` per unit, i.e. up to 333 lines/s |
| `MaxRetentionSec` | unset (no time limit) |
| `ForwardToSyslog` | default yes → everything goes to rsyslog |

The journal is bounded and does not wear the flash. The catch is that it is
lost on every reboot and only covers a few hours. `journalctl -u chibio-control
--since yesterday` does not work on the device. The only persistent history
is in rsyslog's files.

## 2. rsyslog and `/var/log` (on flash: `/dev/mmcblk1p1`, 3.5 GB, 1.2 GB free)

Debian's default `rsyslog.conf` is in use. Our units log with the facility
`daemon` (systemd's default), so each line goes to:
- `/var/log/syslog` (`*.*`): rotated **daily**, keep 7, compressed;
- `/var/log/daemon.log` (`daemon.*`): rotated **weekly**, keep 4, compressed
  from the second rotation on.

`logrotate.timer` runs once a day (00:00). No stanza has `maxsize`. `/var/log`
totals 21 MB today.

What filled it last week (`daemon.log.1`, 8 to 13 Dec: 121 700 lines, 9.8 MB):
- 98.5 % `systemd`: `Started Session N of user root` plus about 10 lines for
  each start and stop of `user@0.service`. That is one block per ssh login,
  4 249 logins. 106 000 of these lines came on Dec 10 alone, about
  9 400 lines/h, from an agent polling over ssh.
- `auth.log.1` holds the same logins: 67 000 lines, 6.8 MB.
- `chibio-supervisor` (the whole stack: HAL and reactors inherit its stderr):
  967 lines in 5 days.

**Worst case.** A unit that floods the journal can reach the journald rate
limit of 333 lines/s. At about 166 bytes per line (measured), that is about
55 kB/s, or 200 MB/h, into *each* of `syslog` and `daemon.log`. The 1.2 GB free
would be gone in about **3 hours**. Logrotate would not help: it runs once a
day and only checks the date.

## 3. How fast our services log

There is no long real-hardware run in the history: the units ran only
briefly, and the journal covers 6 h. The best data is the device-sim campaign
now running on the device (`sim-day`: 8 simulated reactors for 24 h with
fault injection, `RUST_LOG` at the default `info`). Its log
`stacks/cbtk28psN1/logs/supervisor-1.log` holds:
- **9 124 lines, 1.5 MB in 24 h** (about 190 kB per reactor per day). Almost
  all of it is fault handling: `bus unusable` (1 560), `safety pass failed
  (will retry)` (1 900), `reactor initialised` (642), `boot_epoch changed`
  (634), the power-cycle `ERROR` (568), failed adapter operations…
- The peaks are 434 lines in 10 s and 475 in 1 min, during fault storms.
- A healthy run logs only its start-up, joins and calibrations: a few dozen
  lines per reactor per day. Nothing logs at `info` per measurement or per
  cycle.

`chibio-web` logs almost nothing (one `warn!` in the crate; the sim-day
`web-1.log` is 153 bytes).

### Places in the code that log under a persistent fault

| Where | What it logs | Rate | Bounded? |
|---|---|---|---|
| `chibio-control` `coordinator/mod.rs:951` `committing records: {e}` | an error on every pass of the coordinator loop while commits fail (e.g. disk full) | ~4 000 lines/s (the "2 lines per 0.5 ms" finding) | **No.** Fixed on `claude/product-findings-b0cf77` (74fe0e0: retried at the flush interval), **not yet on master** |
| `chibio-hal-core` `lib.rs:433` `bus unusable` | one `warn` per failed operation while the multiplexer is broken | about as fast as clients send requests: 1 560/day in sim-day | yes, by the request rate; the reactors fault and pause |
| `chibio-hal-core` `ops.rs:932` `safety pass failed (will retry)` | one per safety pass per slot | about 1 900/day in sim-day | yes, by the pass interval |
| `chibio-control` `adapters/mod.rs` `adapter HAL operation failed` | one per failed renew/acquire/output | hundreds per day | yes |
| tarpc `ERROR RPC{…}` | one per failed or timed-out RPC (library) | about 100/day in sim-day | yes |
| scripts `log_warn`/`log_error` (`runtime/engine.rs:432`) | each goes to `tracing` and, unless `info`, also as an event into SQLite | the std scripts log only the first failure of a streak (`od.rhai`, `thermostat.rhai`); a user script can log on every run | **No** for user scripts (one line per cycle per script) |
| supervisor respawn and ping (`supervisor.rs:409, 679, 755`) | one per respawn or failed ping | backoff up to `--max-backoff` (60 s) | yes |

So, once the disk-full fix is merged, the stack has no unbounded hot loop
that I could find. The remaining risks are a bug that adds one, and a user
script that logs on every cycle.

## 4. Other files that grow

- **`/tmp` is on the flash**, not tmpfs (it is part of the root
  filesystem). `systemd-tmpfiles` cleans it only at boot (`D /tmp`, no age).
  Our stack writes only the lock file there. Test sockets and throwaway files
  from agents stay until the next reboot.
- **`/run`** (tmpfs, 49 MB): the journal (4.9 MB) and our sockets.
- **`/root/chibio/dev/*`**: agents' binaries and campaign reports, e.g.
  `handover-continuation` is 119 MB (82 MB of it reports). This is dev-time
  only, but nothing cleans it up.
- **nginx** logs are empty (not in use).

## 5. The experiment data (out of scope)

The SQLite data (about 7 MB per reactor per day, measured on sim-day) is not
covered here: the user frees space by deleting old experiments in the UI. Its
WAL is bounded by the checkpoint every 900 s.

## Proposals, ranked by value

| # | Change | Where | Permission? |
|---|---|---|---|
| 1 | **Merge 74fe0e0** (a failing commit is retried at the flush interval, not on every loop pass). This removes the one unbounded hot loop. | code, branch `claude/product-findings-b0cf77` | no (coordinator's merge) |
| 2 | **Cap the size of the flash logs.** In `/etc/logrotate.d/rsyslog` add `maxsize 20M` to both stanzas. Also add a timer drop-in `/etc/systemd/system/logrotate.timer.d/hourly.conf` (`[Timer]` `OnCalendar=` then `OnCalendar=hourly`) so the size is checked every hour. Bound: about 20 MB plus the rotated, compressed copies per file. The worst-case flood is then cut within an hour (about 200 MB). With #3, within 20 MB. | `/etc` | **yes**, two changes |
| 3 | **Per-unit log rate limit** in our own units: `LogRateLimitIntervalSec=60s`, `LogRateLimitBurst=1000` (systemd ≥ 240; the device has 241). journald drops the excess and logs `Suppressed N messages`, so rsyslog never sees it. Average cap: 17 lines/s, about 10 MB/h per file. The real peak in sim-day was 475 lines/min, so normal fault storms pass. With #2, flash use is bounded. | `deploy/chibio-control.service`, `deploy/chibio-web.service` (installed copies in `/etc/systemd/system/chibio-*.service`) | no (our unit files) |
| 4 | **Stop writing our lines twice.** Add `/etc/rsyslog.d/10-chibio.conf`: `if $programname startswith 'chibio-' then { action(type="omfile" file="/var/log/chibio.log") stop }`. Then add a logrotate stanza for `/var/log/chibio.log` (`daily`, `rotate 14`, `maxsize 20M`, `compress`). This halves the flash writes for our lines and gives one file to read for the stack's history. | `/etc` | **yes** |
| 5 | **Less ssh noise while agents work** (dev-time; the largest writer today). On the host: `ControlMaster auto`, `ControlPersist 10m` for `chibio` in `~/.ssh/config`, so polling reuses one connection and no session is logged per command. Or on the device: `loginctl enable-linger root`, which keeps `user@0.service` running and removes about 10 lines per login. | host `~/.ssh/config` (the user's file); device: `/var/lib/systemd/linger` | ask (host); **yes** (device) |
| 6 | **Log repeated HAL errors once per streak.** `bus unusable` (`hal-core/src/lib.rs:433`): `warn` only when `bus_unusable_since` was unset, `debug` after that. Similarly, `safety pass failed` only on the first failure per slot. About 3 500 fewer lines per fault-heavy day. Not done here: it is the HAL's area and a matter of taste, not a flood. | code | no |
| 7 | **Rate-limit script logs in the runtime.** A user script that calls `log_warn` on every cycle writes one journal line and one SQLite event per cycle. The runtime could pass on at most N messages per script per minute, as the std scripts already do by hand. | code (`runtime/engine.rs`) | no; behaviour visible to scripts, so a design decision |
| 8 | Optional: a **persistent, capped journal** in place of rsyslog: create `/var/log/journal`, add a drop-in with `SystemMaxUse=32M`, `SystemKeepFree=200M`, `MaxRetentionSec=1month`, and drop rsyslog's duplicate. This gives `journalctl` history across reboots, with a hard size cap. It is about the same amount of flash writes as #4. Pick #4 or #8, not both. | `/etc`, `/var/log/journal` | **yes** |

Smallest set that makes the flash bounded: **#1 + #3** (no permission
needed) **+ #2** (two changes in `/etc`).

## Code changes on this branch

None. The only hot loop (the commit retry) is already fixed on another branch
(#1). The other candidates (#6, #7) are judgement calls, not clear-cut fixes.

## Decision and what was applied (2026-12-14)

The user chose a persistent, capped journal and no rsyslog (#8, in place of
#2 and #4), plus the unit rate limit (#3). The SQLite data is out of scope:
old experiments are deleted in the UI.

- `deploy/journald-chibio.conf` (installed as
  `/etc/systemd/journald.conf.d/chibio.conf`): `Storage=persistent`,
  `SystemMaxUse=32M`, `SystemKeepFree=200M`, `ForwardToSyslog=no`. The cap
  cannot live in our unit files: journald settings are global, and per-unit
  journals (`LogNamespace=`) need systemd 245 (the device has 241).
- `deploy/chibio-{control,web}.service`: `LogRateLimitIntervalSec=60s`,
  `LogRateLimitBurst=1000`.
- On the device: `/var/log/journal` created, journald restarted and the RAM
  journal flushed to it (journald reports "max 32.0M"), rsyslog disabled
  and stopped; then, on the user's request, its files in `/var/log` deleted
  (21 MB → 6 MB, mostly the journal) and the package purged. `/dev/log`
  belongs to journald, so syslog callers (sshd, cron, `logger`) log into the
  journal (checked with `logger`). The new unit files are installed (daemon-reload;
  `systemctl show` reports the limits). The units were not running, so the
  rate limit has not been seen working yet.
- Setup steps: docs/usermanual.md, section 8.3.
