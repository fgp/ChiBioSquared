# Fault-test report

> **Historical record** of a measurement on 2026-12-10, against the code of that
> day; names, paths and commands in it may no longer exist.

| scenario | tier | seed | result | first failure | virtual s | wall s |
|---|---|---|---|---|---|---|
| sim-stop-hal-500ms | T2-device | 0 | Pass |  | 129 | 128.5 |
| sim-stop-hal-3000ms | T2-device | 0 | Error | invariant V10 reactor 1 at t=306.7 s: run state Paused { reason: "device faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } after the faults ended at t=66 | 312 | 312.4 |
| sim-stop-hal-15000ms | T2-device | 0 | Pass |  | 127 | 127.0 |
| sim-stop-hal-45000ms | T2-device | 0 | Error | invariant V10 reactor 0 at t=348.0 s: run state Paused { reason: "HAL unavailable" } after the faults ended at t=107 | 353 | 353.2 |
| sim-kill-hal | T2-device | 0 | Pass |  | 127 | 127.1 |
| sim-stop-reactor-500ms | T2-device | 0 | Pass |  | 128 | 127.5 |
| sim-stop-reactor-3000ms | T2-device | 0 | Pass |  | 127 | 127.1 |
| sim-stop-reactor-15000ms | T2-device | 0 | Pass |  | 128 | 127.7 |
| sim-stop-reactor-45000ms | T2-device | 0 | Pass |  | 142 | 142.1 |
| sim-kill-reactor | T2-device | 0 | Pass |  | 127 | 127.3 |
| sim-stop-supervisor-500ms | T2-device | 0 | Pass |  | 127 | 127.5 |
| sim-stop-supervisor-3000ms | T2-device | 0 | Pass |  | 127 | 127.3 |
| sim-stop-supervisor-15000ms | T2-device | 0 | Pass |  | 133 | 132.7 |
| sim-stop-supervisor-45000ms | T2-device | 0 | Pass |  | 127 | 127.4 |
| sim-kill-supervisor | T2-device | 0 | Pass |  | 128 | 128.0 |
| sim-stop-web-500ms | T2-device | 0 | Pass |  | 128 | 127.9 |
| sim-stop-web-3000ms | T2-device | 0 | Pass |  | 128 | 128.4 |
| sim-stop-web-15000ms | T2-device | 0 | Pass |  | 128 | 127.9 |
| sim-stop-web-45000ms | T2-device | 0 | Pass |  | 128 | 127.8 |
| sim-kill-web | T2-device | 0 | Pass |  | 129 | 128.8 |

18 of 20 scenarios passed.

### sim-stop-hal-3000ms (T2-device, seed 0): Error
virtual 312 s, wall 312.4 s

harness error: invariant V10 reactor 1 at t=306.7 s: run state Paused { reason: "device faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } after the faults ended at t=66
- **check** t=311.5s `recovered-v10`: recovered-v10: not reached within 240 s: reactor 1 (Some(M1)): Faulted { reason: BusJam { detail: "slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } }
- **cleanup** t=312.4s `end of scenario`: invariant V10 reactor 1 at t=306.7 s: run state Paused { reason: "device faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } after the faults ended at t=66
- **cleanup** t=312.4s `end of scenario`: invariant V10 reactor 1 at t=306.7 s: 0 leases at the end, 2 before the first fault

fault log:
- t=67.8s inject rNone: Stop Hal (hold 3 s)
- t=70.8s clear rNone: Cont Hal

last records:

log supervisor-1.log:
```
2026-12-10T04:36:12.499004Z  INFO chibio_supervisor: chibio-supervisor starting version="0.1.0" backend=sim data_dir=/root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtk5wlgiO/data socket_dir=/tmp/cbtkCaWhyz bin_dir=/root/chibio/dev/rust-wp-ft9-run/bin
2026-12-10T04:36:12.501830Z  INFO chibio_supervisor::supervisor: no current experiment
2026-12-10T04:36:12.502216Z  INFO chibio_supervisor::supervisor: clock trust: Unconfirmed -> Synced
2026-12-10T04:36:12.502305Z  INFO chibio_supervisor::supervisor: clock trust trust=Synced ntp=true newest_commit=None
2026-12-10T04:36:12.503107Z  INFO chibio_supervisor: serving ControlService socket=/tmp/cbtkCaWhyz/control.sock
2026-12-10T04:36:12.512761Z  INFO chibio_supervisor::supervisor: spawning /root/chibio/dev/rust-wp-ft9-run/bin/chibio-hal --backend sim --socket-dir /tmp/cbtkCaWhyz --sim-reactors M0,M1 --sim-seed 7 --sim-initial-temp 30 --sim-watchdog-powers-reactors
2026-12-10T04:36:12.521018Z  INFO chibio_hal::server: chibio-hal starting version="0.1.0" backend=Sim profile=Test socket=/tmp/cbtkCaWhyz/hal.sock
2026-12-10T04:36:12.521463Z  INFO chibio_hal::server: active configuration safety=SafetyConfig { profile: Test, min_setpoint_c: 0.0, max_setpoint_c: 35.0, heater_cutoff_c: 36.0, cutoff_clear_margin_c: 2.0, interlock_read_interval: 2s, overtemp_reads: 3, max_heater_duty: 1.0, max_stir: 1.0, max_pump_run: 300s, max_pulse: 3600s, max_heat_ttl: 30s, max_uv_ttl: 120s, default_lease: 30s, min_lease: 1s, max_lease: 120s, powercycle_off_s: 3s } watchdog=WatchdogConfig { enabled: true, high: 50ms, low: 150ms, boot_wait: 2s }
2026-12-10T04:36:12.521844Z  INFO chibio_hal_core: HAL core starting profile=Test safety=SafetyConfig { profile: Test, min_setpoint_c: 0.0, max_setpoint_c: 35.0, heater_cutoff_c: 36.0, cutoff_clear_margin_c: 2.0, interlock_read_interval: 2s, overtemp_reads: 3, max_heater_duty: 1.0, max_stir: 1.0, max_pump_run: 300s, max_pulse: 3600s, max_heat_ttl: 30s, max_uv_ttl: 120s, default_lease: 30s, min_lease: 1s, max_lease: 120s, powercycle_off_s: 3s } backend=Sim
2026-12-10T04:36:12.522753Z  INFO chibio_hal_core::threads: watchdog toggling
2026-12-10T04:36:14.527488Z  INFO chibio_hal_core::ops: reactor initialised device=13958256995971750411 slot=M1 boot_epoch=1 led=V1
2026-12-10T04:36:14.527867Z  INFO chibio_hal_core::ops: reactor initialised device=1298249934490648702 slot=M0 boot_epoch=1 led=V1
2026-12-10T04:36:14.530441Z  INFO chibio_hal::server: HAL ready socket=/tmp/cbtkCaWhyz/hal.sock
2026-12-10T04:36:15.033899Z  INFO chibio_supervisor::supervisor: chibio-hal ready pid=12549 backend=Sim safety=Test
2026-12-10T04:36:15.269491Z  INFO chibio_supervisor::supervisor: new device: starting its reactor process device=1298249934490648702 slot=Some(M0)
2026-12-10T04:36:15.270179Z  INFO chibio_supervisor::supervisor: new device: starting its reactor process device=13958256995971750411 slot=Some(M1)
2026-12-10T04:36:15.277876Z  INFO chibio_hal_core::ops: leases force-released device=13958256995971750411 n=0 prefix=None
2026-12-10T04:36:15.283518Z  INFO chibio_supervisor::supervisor: spawning /root/chibio/dev/rust-wp-ft9-run/bin/chibio-reactor --device 13958256995971750411 --socket-dir /tmp/cbtkCaWhyz --data-dir /root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtk5wlgiO/data --script-dir /root/chibio/dev/rust-wp-ft9-run/scripts device=13958256995971750411
2026-12-10T04:36:15.285272Z  INFO chibio_hal_core::ops: leases force-released device=1298249934490648702 n=0 prefix=None
2026-12-10T04:36:15.287306Z  INFO chibio_supervisor::supervisor: spawning /root/chibio/dev/rust-wp-ft9-run/bin/chibio-reactor --device 1298249934490648702 --socket-dir /tmp/cbtkCaWhyz --data-dir /root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtk5wlgiO/data --script-dir /root/chibio/dev/rust-wp-ft9-run/scripts device=1298249934490648702
2026-12-10T04:36:15.294349Z  INFO chibio_reactor: chibio-reactor starting version="0.1.0" device=13958256995971750411 data_dir=/root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtk5wlgiO/data socket_dir=/tmp/cbtkCaWhyz
2026-12-10T04:36:15.301718Z  INFO chibio_reactor: chibio-reactor starting version="0.1.0" device=1298249934490648702 data_dir=/root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtk5wlgiO/data socket_dir=/tmp/cbtkCaWhyz
2026-12-10T04:36:15.362775Z  INFO chibio_reactor: no current experiment
2026-12-10T04:36:15.363618Z  INFO chibio_reactor: serving socket=/tmp/cbtkCaWhyz/reactor-13958256995971750411.sock
2026-12-10T04:36:15.380941Z  INFO chibio_reactor: no current experiment
2026-12-10T04:36:15.381791Z  INFO chibio_reactor: serving socket=/tmp/cbtkCaWhyz/reactor-1298249934490648702.sock
2026-12-10T04:36:15.797929Z  INFO chibio_supervisor::supervisor: reactor process up device=13958256995971750411 pid=12576
2026-12-10T04:36:15.810712Z  INFO chibio_supervisor::supervisor: reactor process up device=1298249934490648702 pid=12577
2026-12-10T04:36:16.018727Z  INFO chibio_supervisor::supervisor: experiment created folder=2026-12-10T04-36-15_stack-rig name=stack rig
2026-12-10T04:36:16.038868Z  INFO chibio_control::coordinator: joining experiment experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:36:16.043551Z  INFO chibio_control::coordinator: joining experiment experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:36:16.349199Z  INFO chibio_control::coordinator: joined the experiment experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:36:17.040170Z  INFO chibio_control::coordinator: joined the experiment experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:36:20.871095Z  INFO chibio_supervisor::supervisor: device joined the experiment device=1298249934490648702 experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:36:20.871329Z  INFO chibio_supervisor::supervisor: device joined the experiment device=13958256995971750411 experiment=2026-12-10T04-36-15_stack-rig
2026-12-10T04:37:13.081527Z  INFO chibio_control::runtime::host: script deactivated script=od_calibration by=self
2026-12-10T04:37:13.123301Z  INFO chibio_control::runtime::host: script deactivated script=od_calibration by=self
2026-12-10T04:37:23.316947Z ERROR chibio_hal_core::state: HEAT/UV/pump may be on without a confirmed off: controlled power cycle scheduled unless an off succeeds slot=M1 why="bus jam with a pump running" in_s=24.051773328
2026-12-10T04:37:23.317270Z  WARN chibio_hal_core::state: slot jams the bus: quarantined slot=M1 attempts=0 retry_in=30s detail="slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)"
2026-12-10T04:37:23.317367Z  WARN chibio_hal_core::state: reactor faulted device=13958256995971750411 slot=Some(M1) reason=bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:37:23.317491Z ERROR chibio_hal_core: jammed reactor may still be heating (HEAT/UV on): emergency off slot=M1
2026-12-10T04:37:23.317595Z ERROR chibio_hal_core: emergency off failed: controlled power cycle of all reactors scheduled slot=M1 error=slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT) in_s=24.051773328
2026-12-10T04:37:23.317692Z  WARN chibio_hal_core::ops: safety pass failed (will retry) device=13958256995971750411 slot=M1 error=bus error: slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:37:23.324424Z  WARN chibio_control::runtime::engine: pump2 ended early (fault) after 3.7 s of 15.8 s script=cycle
2026-12-10T04:37:23.355105Z  WARN chibio_control::coordinator: pausing the run: device faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:37:23.816192Z  WARN chibio_hal_core::ops: power loss detected: re-initialising device=1298249934490648702 slot=M0
2026-12-10T04:37:23.816570Z  INFO chibio_hal_core::ops: reactor initialised device=1298249934490648702 slot=M0 boot_epoch=2 led=V1
2026-12-10T04:37:23.818562Z  WARN chibio_control::runtime::engine: pump2 ended early (fault) after 4.2 s of 15.8 s script=cycle
2026-12-10T04:37:23.825646Z  WARN chibio_control::adapters: HAL boot_epoch changed: re-applying all desired outputs epoch=2
2026-12-10T04:37:23.834943Z  WARN chibio_control::adapters: adapter HAL operation failed key="renew" error=device 13958256995971750411 is faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:37:25.364163Z  WARN chibio_control::adapters: adapter HAL operation failed key="acquire" error=device 13958256995971750411 is faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:37:47.588166Z ERROR chibio_hal_core::threads: CONTROLLED POWER CYCLE of all reactors: a jammed reactor may still be heating and could not be switched off hot=[(M1, Some(DeviceId("13958256995971750411")))] off_s=3.0
2026-12-10T04:37:47.729029Z ERROR chibio_hal_core::threads: HAL unhealthy: watchdog stopped (reactors lose power) reason=controlled power cycle of all reactors (a jammed reactor may still be heating)
2026-12-10T04:37:47.729260Z ERROR chibio_hal_core::state: HEAT/UV/pump may be on without a confirmed off: controlled power cycle scheduled unless an off succeeds slot=M0 why="watchdog pause" in_s=29.515221243
2026-12-10T04:37:50.590476Z  WARN chibio_hal_core::threads: controlled power cycle: watchdog resumes
2026-12-10T04:37:50.731724Z  INFO chibio_hal_core::threads: watchdog toggling
2026-12-10T04:37:52.842064Z  INFO chibio_hal_core::threads: watchdog resumed: re-initialising all reactors
2026-12-10T04:37:52.843135Z  INFO chibio_hal_core::state: off confirmed slot=M0
2026-12-10T04:37:52.843288Z  INFO chibio_hal_core::ops: reactor initialised device=1298249934490648702 slot=M0 boot_epoch=3 led=V1
2026-12-10T04:37:53.403471Z  WARN chibio_control::adapters: HAL boot_epoch changed: re-applying all desired outputs epoch=3
2026-12-10T04:38:17.362657Z  INFO chibio_hal_core::threads: controlled power cycle no longer needed (jam cleared)
2026-12-10T04:41:23.958788Z  INFO chibio_control::runtime::host: script deactivated script=thermostat by=user
2026-12-10T04:41:23.960479Z  INFO chibio_control::runtime::host: script deactivated script=cycle by=user
2026-12-10T04:41:23.982581Z  INFO chibio_control::runtime::host: script deactivated script=thermostat by=user
2026-12-10T04:41:23.991104Z  INFO chibio_control::runtime::host: script deactivated script=cycle by=user
```

### sim-stop-hal-45000ms (T2-device, seed 0): Error
virtual 353 s, wall 353.2 s

harness error: invariant V10 reactor 0 at t=348.0 s: run state Paused { reason: "HAL unavailable" } after the faults ended at t=107
- **check** t=352.4s `recovered-v10`: recovered-v10: not reached within 240 s: reactor 0 (Some(M0)): Faulted { reason: BusJam { detail: "slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } }; reactor 1 (Some(M1)): Faulted { reason: BusJam { detail: "slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled" } }
- **cleanup** t=353.2s `end of scenario`: invariant V10 reactor 0 at t=348.0 s: run state Paused { reason: "HAL unavailable" } after the faults ended at t=107
- **cleanup** t=353.2s `end of scenario`: invariant V10 reactor 0 at t=348.0 s: 0 leases at the end, 2 before the first fault
- **cleanup** t=353.2s `end of scenario`: invariant V10 reactor 1 at t=348.0 s: run state Paused { reason: "HAL unavailable" } after the faults ended at t=107
- **cleanup** t=353.2s `end of scenario`: invariant V10 reactor 1 at t=348.0 s: 0 leases at the end, 2 before the first fault

fault log:
- t=66.7s inject rNone: Stop Hal (hold 45 s)
- t=111.7s clear rNone: Cont Hal

last records:

log supervisor-1.log:
```
2026-12-10T04:43:31.911008Z  INFO chibio_hal::server: active configuration safety=SafetyConfig { profile: Test, min_setpoint_c: 0.0, max_setpoint_c: 35.0, heater_cutoff_c: 36.0, cutoff_clear_margin_c: 2.0, interlock_read_interval: 2s, overtemp_reads: 3, max_heater_duty: 1.0, max_stir: 1.0, max_pump_run: 300s, max_pulse: 3600s, max_heat_ttl: 30s, max_uv_ttl: 120s, default_lease: 30s, min_lease: 1s, max_lease: 120s, powercycle_off_s: 3s } watchdog=WatchdogConfig { enabled: true, high: 50ms, low: 150ms, boot_wait: 2s }
2026-12-10T04:43:31.911374Z  INFO chibio_hal_core: HAL core starting profile=Test safety=SafetyConfig { profile: Test, min_setpoint_c: 0.0, max_setpoint_c: 35.0, heater_cutoff_c: 36.0, cutoff_clear_margin_c: 2.0, interlock_read_interval: 2s, overtemp_reads: 3, max_heater_duty: 1.0, max_stir: 1.0, max_pump_run: 300s, max_pulse: 3600s, max_heat_ttl: 30s, max_uv_ttl: 120s, default_lease: 30s, min_lease: 1s, max_lease: 120s, powercycle_off_s: 3s } backend=Sim
2026-12-10T04:43:31.912501Z  INFO chibio_hal_core::threads: watchdog toggling
2026-12-10T04:43:33.915654Z  INFO chibio_hal_core::ops: reactor initialised device=13958256995971750411 slot=M1 boot_epoch=1 led=V1
2026-12-10T04:43:33.916340Z  INFO chibio_hal_core::ops: reactor initialised device=1298249934490648702 slot=M0 boot_epoch=1 led=V1
2026-12-10T04:43:33.918789Z  INFO chibio_hal::server: HAL ready socket=/tmp/cbtkcCdXjD/hal.sock
2026-12-10T04:43:34.418835Z  INFO chibio_supervisor::supervisor: chibio-hal ready pid=12960 backend=Sim safety=Test
2026-12-10T04:43:34.659473Z  INFO chibio_supervisor::supervisor: new device: starting its reactor process device=1298249934490648702 slot=Some(M0)
2026-12-10T04:43:34.660273Z  INFO chibio_supervisor::supervisor: new device: starting its reactor process device=13958256995971750411 slot=Some(M1)
2026-12-10T04:43:34.668254Z  INFO chibio_hal_core::ops: leases force-released device=13958256995971750411 n=0 prefix=None
2026-12-10T04:43:34.670220Z  INFO chibio_supervisor::supervisor: spawning /root/chibio/dev/rust-wp-ft9-run/bin/chibio-reactor --device 13958256995971750411 --socket-dir /tmp/cbtkcCdXjD --data-dir /root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtkYgw1tz/data --script-dir /root/chibio/dev/rust-wp-ft9-run/scripts device=13958256995971750411
2026-12-10T04:43:34.671638Z  INFO chibio_hal_core::ops: leases force-released device=1298249934490648702 n=0 prefix=None
2026-12-10T04:43:34.676243Z  INFO chibio_supervisor::supervisor: spawning /root/chibio/dev/rust-wp-ft9-run/bin/chibio-reactor --device 1298249934490648702 --socket-dir /tmp/cbtkcCdXjD --data-dir /root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtkYgw1tz/data --script-dir /root/chibio/dev/rust-wp-ft9-run/scripts device=1298249934490648702
2026-12-10T04:43:34.689034Z  INFO chibio_reactor: chibio-reactor starting version="0.1.0" device=13958256995971750411 data_dir=/root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtkYgw1tz/data socket_dir=/tmp/cbtkcCdXjD
2026-12-10T04:43:34.693530Z  INFO chibio_reactor: chibio-reactor starting version="0.1.0" device=1298249934490648702 data_dir=/root/chibio/dev/rust-wp-ft9-run/report/20261210-133353/stacks/cbtkYgw1tz/data socket_dir=/tmp/cbtkcCdXjD
2026-12-10T04:43:34.753237Z  INFO chibio_reactor: no current experiment
2026-12-10T04:43:34.754078Z  INFO chibio_reactor: serving socket=/tmp/cbtkcCdXjD/reactor-13958256995971750411.sock
2026-12-10T04:43:34.777097Z  INFO chibio_reactor: no current experiment
2026-12-10T04:43:34.777936Z  INFO chibio_reactor: serving socket=/tmp/cbtkcCdXjD/reactor-1298249934490648702.sock
2026-12-10T04:43:35.188283Z  INFO chibio_supervisor::supervisor: reactor process up device=13958256995971750411 pid=12981
2026-12-10T04:43:35.201887Z  INFO chibio_supervisor::supervisor: reactor process up device=1298249934490648702 pid=12982
2026-12-10T04:43:35.409738Z  INFO chibio_supervisor::supervisor: experiment created folder=2026-12-10T04-43-35_stack-rig name=stack rig
2026-12-10T04:43:35.432819Z  INFO chibio_control::coordinator: joining experiment experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:43:35.436458Z  INFO chibio_control::coordinator: joining experiment experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:43:35.740539Z  INFO chibio_control::coordinator: joined the experiment experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:43:36.070358Z  INFO chibio_control::coordinator: joined the experiment experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:43:40.251135Z  INFO chibio_supervisor::supervisor: device joined the experiment device=1298249934490648702 experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:43:40.251379Z  INFO chibio_supervisor::supervisor: device joined the experiment device=13958256995971750411 experiment=2026-12-10T04-43-35_stack-rig
2026-12-10T04:44:31.984405Z  INFO chibio_control::runtime::host: script deactivated script=od_calibration by=self
2026-12-10T04:44:32.026976Z  INFO chibio_control::runtime::host: script deactivated script=od_calibration by=self
2026-12-10T04:44:41.762432Z ERROR RPC{rpc.deadline=2026-12-10T04:44:41.760325540Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:41.763221Z  WARN chibio_control::coordinator: HAL poll failed (1/3): timeout: info: deadline of 3s exceeded
2026-12-10T04:44:41.794585Z ERROR RPC{rpc.deadline=2026-12-10T04:44:41.792507695Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:41.795289Z  WARN chibio_control::coordinator: HAL poll failed (1/3): timeout: info: deadline of 3s exceeded
2026-12-10T04:44:44.769151Z ERROR RPC{rpc.deadline=2026-12-10T04:44:44.767348553Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:44.769739Z  WARN chibio_control::coordinator: HAL poll failed (2/3): timeout: info: deadline of 3s exceeded
2026-12-10T04:44:44.801229Z ERROR RPC{rpc.deadline=2026-12-10T04:44:44.798986198Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:44.801915Z  WARN chibio_control::coordinator: HAL poll failed (2/3): timeout: info: deadline of 3s exceeded
2026-12-10T04:44:47.776410Z ERROR RPC{rpc.deadline=2026-12-10T04:44:47.773905141Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:47.777170Z  WARN chibio_control::coordinator: HAL unavailable: timeout: info: deadline of 3s exceeded (3 failed polls)
2026-12-10T04:44:47.780766Z  WARN chibio_control::coordinator: pausing the run: HAL unavailable
2026-12-10T04:44:47.807429Z ERROR RPC{rpc.deadline=2026-12-10T04:44:47.805423710Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:47.808176Z  WARN chibio_control::coordinator: HAL unavailable: timeout: info: deadline of 3s exceeded (3 failed polls)
2026-12-10T04:44:47.811482Z  WARN chibio_control::coordinator: pausing the run: HAL unavailable
2026-12-10T04:44:49.534303Z ERROR RPC{rpc.deadline=2026-12-10T04:44:49.532646280Z otel.kind="client" otel.name=HalService.health rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:49.534861Z  WARN chibio_supervisor::supervisor: chibio-hal health failed (1/6): timeout: health: deadline of 10s exceeded
2026-12-10T04:44:49.817809Z ERROR RPC{rpc.deadline=2026-12-10T04:44:49.815819249Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:50.186234Z ERROR RPC{rpc.deadline=2026-12-10T04:44:50.184665112Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:50.782851Z ERROR RPC{rpc.deadline=2026-12-10T04:44:50.781424762Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:50.814028Z ERROR RPC{rpc.deadline=2026-12-10T04:44:50.812374073Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:53.788906Z ERROR RPC{rpc.deadline=2026-12-10T04:44:53.786978835Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:53.820575Z ERROR RPC{rpc.deadline=2026-12-10T04:44:53.818460115Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:56.794513Z ERROR RPC{rpc.deadline=2026-12-10T04:44:56.793279497Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:56.827325Z ERROR RPC{rpc.deadline=2026-12-10T04:44:56.824702405Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:59.787943Z ERROR RPC{rpc.deadline=2026-12-10T04:44:59.785448098Z otel.kind="client" otel.name=HalService.health rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:59.788566Z  WARN chibio_supervisor::supervisor: chibio-hal health failed (2/6): timeout: health: deadline of 10s exceeded
2026-12-10T04:44:59.800887Z ERROR RPC{rpc.deadline=2026-12-10T04:44:59.798971615Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:44:59.833519Z ERROR RPC{rpc.deadline=2026-12-10T04:44:59.831453005Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:02.806607Z ERROR RPC{rpc.deadline=2026-12-10T04:45:02.804809816Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:02.820854Z ERROR RPC{rpc.deadline=2026-12-10T04:45:02.819428101Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:02.840063Z ERROR RPC{rpc.deadline=2026-12-10T04:45:02.837824673Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:03.188608Z ERROR RPC{rpc.deadline=2026-12-10T04:45:03.187191988Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:05.812633Z ERROR RPC{rpc.deadline=2026-12-10T04:45:05.811119993Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:05.845801Z ERROR RPC{rpc.deadline=2026-12-10T04:45:05.843801495Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:08.824626Z ERROR RPC{rpc.deadline=2026-12-10T04:45:08.823054563Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:08.852317Z ERROR RPC{rpc.deadline=2026-12-10T04:45:08.850240713Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:09.783028Z ERROR RPC{rpc.deadline=2026-12-10T04:45:09.780381501Z otel.kind="client" otel.name=HalService.devices rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:10.041269Z ERROR RPC{rpc.deadline=2026-12-10T04:45:10.039120140Z otel.kind="client" otel.name=HalService.health rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:10.041881Z  WARN chibio_supervisor::supervisor: chibio-hal health failed (3/6): timeout: health: deadline of 10s exceeded
2026-12-10T04:45:11.830606Z ERROR RPC{rpc.deadline=2026-12-10T04:45:11.829133432Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:11.863874Z ERROR RPC{rpc.deadline=2026-12-10T04:45:11.862468481Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:12.650988Z ERROR RPC{rpc.deadline=2026-12-10T04:45:12.648771669Z otel.kind="client" otel.name=HalService.renew rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:12.651552Z  WARN chibio_control::adapters: adapter HAL operation failed key="renew" error=timeout: renew: deadline of 30s exceeded
2026-12-10T04:45:12.669128Z ERROR RPC{rpc.deadline=2026-12-10T04:45:12.666986625Z otel.kind="client" otel.name=HalService.renew rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:12.669614Z  WARN chibio_control::adapters: adapter HAL operation failed key="renew" error=timeout: renew: deadline of 30s exceeded
2026-12-10T04:45:14.836866Z ERROR RPC{rpc.deadline=2026-12-10T04:45:14.835148435Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:14.869878Z ERROR RPC{rpc.deadline=2026-12-10T04:45:14.868125088Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:15.654617Z ERROR RPC{rpc.deadline=2026-12-10T04:45:15.652517236Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:15.672129Z ERROR RPC{rpc.deadline=2026-12-10T04:45:15.670364131Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:15.824080Z ERROR RPC{rpc.deadline=2026-12-10T04:45:15.821975039Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:16.190488Z ERROR RPC{rpc.deadline=2026-12-10T04:45:16.189601519Z otel.kind="client" otel.name=HalService.wait_events rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:17.842767Z ERROR RPC{rpc.deadline=2026-12-10T04:45:17.841086907Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:17.876220Z ERROR RPC{rpc.deadline=2026-12-10T04:45:17.873803741Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:20.294479Z ERROR RPC{rpc.deadline=2026-12-10T04:45:20.292457143Z otel.kind="client" otel.name=HalService.health rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:20.295024Z  WARN chibio_supervisor::supervisor: chibio-hal health failed (4/6): timeout: health: deadline of 10s exceeded
2026-12-10T04:45:20.850458Z ERROR RPC{rpc.deadline=2026-12-10T04:45:20.848436637Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:20.886530Z ERROR RPC{rpc.deadline=2026-12-10T04:45:20.884485530Z otel.kind="client" otel.name=HalService.info rpc.trace_id=00}: tarpc::client::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:23.612252Z ERROR RPC{rpc.trace_id=00 rpc.deadline=2026-12-10T04:44:50.185387029Z otel.kind="server" otel.name="HalService.wait_events"}: tarpc::server::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:23.612722Z ERROR RPC{rpc.trace_id=00 rpc.deadline=2026-12-10T04:44:49.816289597Z otel.kind="server" otel.name="HalService.wait_events"}: tarpc::server::in_flight_requests: DeadlineExceeded
2026-12-10T04:45:23.616552Z  INFO chibio_hal_core::threads: lease expired: resources safed device=1298249934490648702 lease=lease-385c42418263dadf
2026-12-10T04:45:23.616803Z  INFO chibio_hal_core::threads: lease expired: resources safed device=1298249934490648702 lease=lease-385c42418263dae3
2026-12-10T04:45:23.616956Z  INFO chibio_hal_core::threads: lease expired: resources safed device=13958256995971750411 lease=lease-385c42418263dae1
2026-12-10T04:45:23.617034Z  INFO chibio_hal_core::threads: lease expired: resources safed device=13958256995971750411 lease=lease-385c42418263dae4
2026-12-10T04:45:23.617402Z ERROR chibio_hal_core::state: HEAT/UV/pump may be on without a confirmed off: controlled power cycle scheduled unless an off succeeds slot=M1 why="bus jam with a pump running" in_s=0.0
2026-12-10T04:45:23.617530Z  WARN chibio_hal_core::state: slot jams the bus: quarantined slot=M1 attempts=0 retry_in=30s detail="slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)"
2026-12-10T04:45:23.617606Z  WARN chibio_hal_core::state: reactor faulted device=13958256995971750411 slot=Some(M1) reason=bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:45:23.617709Z ERROR chibio_hal_core: jammed reactor may still be heating (HEAT/UV on): emergency off slot=M1
2026-12-10T04:45:23.617827Z ERROR chibio_hal_core: emergency off failed: controlled power cycle of all reactors scheduled slot=M1 error=slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT) in_s=0.0
2026-12-10T04:45:23.617939Z  WARN chibio_hal_core::ops: safety pass failed (will retry) device=13958256995971750411 slot=M1 error=bus error: slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:45:23.618132Z ERROR chibio_hal_core::state: HEAT/UV/pump may be on without a confirmed off: controlled power cycle scheduled unless an off succeeds slot=M0 why="bus jam with a pump running" in_s=0.0
2026-12-10T04:45:23.618244Z  WARN chibio_hal_core::state: slot jams the bus: quarantined slot=M0 attempts=0 retry_in=30s detail="slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)"
2026-12-10T04:45:23.618302Z  WARN chibio_hal_core::state: reactor faulted device=1298249934490648702 slot=Some(M0) reason=bus jam: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:45:23.618374Z ERROR chibio_hal_core: jammed reactor may still be heating (HEAT/UV on): emergency off slot=M0
2026-12-10T04:45:23.618443Z ERROR chibio_hal_core: emergency off failed: controlled power cycle of all reactors scheduled slot=M0 error=slot jams the bus: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT) in_s=0.0
2026-12-10T04:45:23.618506Z  WARN chibio_hal_core::ops: safety pass failed (will retry) device=1298249934490648702 slot=M0 error=bus error: slot jams the bus: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)
2026-12-10T04:45:23.618988Z ERROR chibio_hal_core::threads: CONTROLLED POWER CYCLE of all reactors: a jammed reactor may still be heating and could not be switched off hot=[(M0, Some(DeviceId("1298249934490648702"))), (M1, Some(DeviceId("13958256995971750411")))] off_s=3.0
2026-12-10T04:45:23.664104Z  WARN chibio_control::runtime::engine: pump2 ended early (lease_lost) after 45.1 s of 15.8 s script=cycle
2026-12-10T04:45:23.683635Z  WARN chibio_control::runtime::engine: pump2 ended early (lease_lost) after 45.1 s of 15.8 s script=cycle
2026-12-10T04:45:23.694736Z  WARN chibio_control::adapters: adapter HAL operation failed key="renew" error=device 1298249934490648702 is faulted: bus jam: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:45:23.715022Z  WARN chibio_control::adapters: adapter HAL operation failed key="renew" error=device 13958256995971750411 is faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:45:23.750238Z  WARN chibio_control::adapters: adapter HAL operation failed key="acquire" error=device 1298249934490648702 is faulted: bus jam: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M0 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:45:23.765815Z  WARN chibio_control::adapters: adapter HAL operation failed key="acquire" error=device 13958256995971750411 is faulted: bus jam: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT); HEAT/UV may be on; emergency off failed (slot jams the bus: slot M1 is unpowered: timeout waiting for bus ready (ETIMEDOUT)); controlled power cycle scheduled
2026-12-10T04:45:23.819596Z ERROR chibio_hal_core::threads: HAL unhealthy: watchdog stopped (reactors lose power) reason=controlled power cycle of all reactors (a jammed reactor may still be heating)
2026-12-10T04:45:26.621822Z  WARN chibio_hal_core::threads: controlled power cycle: watchdog resumes
2026-12-10T04:45:26.622689Z  INFO chibio_hal_core::threads: watchdog toggling
2026-12-10T04:45:28.873500Z  INFO chibio_hal_core::threads: watchdog resumed: re-initialising all reactors
2026-12-10T04:49:24.273392Z  INFO chibio_control::runtime::host: script deactivated script=thermostat by=user
2026-12-10T04:49:24.275895Z  INFO chibio_control::runtime::host: script deactivated script=cycle by=user
2026-12-10T04:49:24.294157Z  INFO chibio_control::runtime::host: script deactivated script=thermostat by=user
2026-12-10T04:49:24.297965Z  INFO chibio_control::runtime::host: script deactivated script=cycle by=user
```

