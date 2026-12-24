# ChiBioSquared: the hardware abstraction layer (HAL)

This document describes the HAL of ChiBioSquared: what it is responsible
for, its interface, the safety mechanisms it enforces and how it handles
faults. The overall system is described in [design.md](design.md); how to
build, deploy and run the binaries in [DEVELOPMENT.md](DEVELOPMENT.md); the
electronics (parts, driver stages, I2C structure) in
[hardware.md](hardware.md).

"Legacy" is the Python `app.py` (see
[legacy-architecture.md](legacy-architecture.md)). Every hardware value in
this document (ranges, frequencies, sequences, timings) comes from the
legacy software, the only range known to be safe for this hardware.

Contents:

1. [Role and structure](#1-role-and-structure)
2. [Interface](#2-interface)
3. [Leases and TTLs](#3-leases-and-ttls)
4. [Safety limits and actuator envelope](#4-safety-limits-and-actuator-envelope)
5. [Thermal interlock](#5-thermal-interlock)
6. [Atomic measurements](#6-atomic-measurements)
7. [Faults and recovery](#7-faults-and-recovery)
8. [Watchdog](#8-watchdog)
9. [Threads, executor and locking](#9-threads-executor-and-locking)
10. [Backends and drivers](#10-backends-and-drivers)
11. [Tools](#11-tools)

---

## 1. Role and structure

### 1.1 Responsibilities

The HAL is the one process that touches the hardware.

* **Sole owner of the I2C bus and the GPIOs.** All eight reactor slots share
  one multiplexed bus. One owner serialises access without locking between
  processes, and is the natural owner of the hardware watchdog.
* **Coarse operations, not register access.** Clients ask for "set the
  heater to 0.3 for at most 30 s", "run pump 1 forward for 1.2 s", "measure
  these bands with the laser at 0.5". Each operation is atomic for its
  reactor.
* **The safety layer.** The HAL enforces leases, TTLs, the actuator
  envelope and the thermal interlock below every client, whatever the
  client does or fails to do. Nothing above the HAL can change these rules.
* **Fault isolation per reactor.** A failing reactor becomes `Faulted`; the
  others keep running. The process never exits because of a reactor fault.
* **No control policy.** The HAL holds no control loops and knows nothing
  about experiments, scripts, setpoints or calibration. The thermostat, OD
  regulation and all other loops are scripts in the reactor process
  ([controlscripts.md](controlscripts.md)). This keeps policy out of the
  single point of failure and lets every loop be tested on the simulator.

The hardware is not fool-proof: overheating can burn out the heating
element and over-driving actuators can destroy them. That is why the limits
are enforced here and not left to scripts.

### 1.2 Hardware

One control computer (a BeagleBone Black) drives up to eight reactors, each
with a pump board.

* **Bus.** I2C bus 2 (`/dev/i2c-2`) with a TCA9548A-style multiplexer at
  `0x74`. Slot `Mi` (`M0`…`M7`) is multiplexer channel `i`, selected by
  writing the mask `1 << i`. All reactors use the same chip addresses, so
  only one can be on the bus at a time.
* **Chips per reactor.** The "external" thermometer `0x1b` is not one of
  them: it sits on the control board (below).

| Address | Chip | Use | Driver (`chibio-hal/src/drivers/`) |
|---|---|---|---|
| `0x18` | MCP9808 | internal (board) thermometer; also the presence probe | `mcp9808` |
| `0x5a` | MLX90614 | IR thermometer (the culture); its ID words are the reactor's identity | `mlx90614` |
| `0x39` | AS7341 | 11-channel spectrometer, six ADCs | `as7341` |
| `0x48` | DAC | drive of the 650 nm laser | `dac` |
| `0x60` | PCA9685 | PWM: LEDs A–I, UV, stirrer, heater | `pca9685` |
| `0x61` | PCA9685 (pump board) | PWM: two H-bridge inputs per pump, pumps 1–4 | `pca9685` |

* **GPIOs** (sysfs; after a boot they are inputs, and the HAL sets them up
  as outputs when it starts, as the legacy code does):

| Pin | GPIO | Use |
|---|---|---|
| P8_11 | `gpio45` | hardware watchdog: **the reactors are powered only while it toggles** (section 8) |
| P8_15 | `gpio47` | multiplexer RESET, active low, kept high (control board V1.2 and later) |
| P8_17 | `gpio27` | data input of the power latch (below), set high at start-up as in legacy (control board V1.2 and later) |

* **Reactor identity.** A reactor is identified by its `DeviceId`: the four
  ID words of its IR thermometer (SMBus `0x3C`–`0x3F`), concatenated as
  unpadded decimal strings exactly like the legacy `GetID()`, for example
  `49163623021729157794`. A word of `0xFFFF` is a faulty read, which is retried. The slot is only where the reactor is plugged in
  now. The HAL routes every operation by device ID to the device's current
  slot; no layer above addresses slots.

The rest of this section describes the electronics. No schematic is public.
The netlist was reconstructed from the published manufacturing files of
control board V1.2 and reactor V1.3
([BOM13.zip](https://chi.bio/wp-content/uploads/2021/05/BOM13.zip)). The
version printed on our own control board has not been checked. Each fact
carries its source:

| Mark | Meaning |
|---|---|
| **[files]** | read from the manufacturing files or a datasheet; not measured on our device |
| **[device]** | observed on our device |
| **[inferred]** | concluded from the above, not confirmed |

#### Power switching

* **Watchdog chip: ST STWD100NYWY3F.**
  Its input is P8_11. Without an edge for 1.6 s (1.12–2.24 s over the
  tolerance) it pulls its output low for 140–280 ms **[files]**
  ([datasheet](https://www.st.com/resource/en/datasheet/stwd100.pdf)). The
  reactors drop out 1.5–1.9 s after the last toggle **[device]**.
* **Latch: NC7SZ175**, a D flip-flop. The watchdog's output clears it; P8_11
  is its clock and P8_17 its data input. A rising edge of P8_11 copies
  P8_17 to the output, and the output switches the power **[files]**
  ([datasheet](https://www.onsemi.com/pdf/datasheet/nc7sz175-d.pdf)).
  Consequences **[inferred]**:
  * After a trip the power stays off until the next rising edge of P8_11
    that finds P8_17 high.
  * P8_17 low cuts the power at the next rising edge of P8_11, although the
    watchdog is being toggled. Nothing uses this, and it is untested.
  * P8_17 alone changes nothing; it takes effect only at an edge.
* **The latch output goes to two places [files]:** a load switch on the
  control board, and every reactor's control socket. The control board
  supplies no power to the reactors; each has its own 12 V supply. In the
  reactor the signal enables the 3.3 V regulator, which in turn enables the
  6 V regulator **[inferred]** from the wiring.

| Rail | While the power is cut | Feeds |
|---|---|---|
| Reactor 3.3 V, 6 V | **off** | all chips of the reactor, LEDs, stirrer, pump board |
| Control board, switched 3.3 V | **off** | multiplexer, **all** I2C pull-ups, thermometer `0x1b` |
| Reactor 12 V | **stays on** | heater, UV LED, input of the regulators |
| BeagleBone 3.3 V | **stays on** | watchdog chip, latch |

**The power cut does not disconnect the heater or the UV LED [files].** Both
keep their 12 V; only the drive of the transistor that switches them goes
(the heater's MOSFET gate has a 10 kΩ pull-down). So a transistor that has
failed short keeps the heater or the UV LED on, whatever the HAL or the
watchdog does. Only unplugging the reactor's 12 V supply stops it.

#### I2C path

* P9_19 (SCL) and P9_20 (SDA) go straight to the multiplexer, and its
  channels straight to the reactors: there is no buffer or level shifter in
  between **[files]**. Pull-ups: 2.2 kΩ on the BeagleBone side, 1.5 kΩ on
  each channel.
* **While the power is cut, the whole bus is dead**, also with no channel
  selected and after a multiplexer reset: every transfer fails with
  `EBUSY`. The first transfer after the power dropped fails with
  `ETIMEDOUT`, even if the power is back by then; the next one works again
  **[device]**. The multiplexer is unpowered, and the pull-ups lead to a
  dead rail and hold the lines low **[inferred]**. The state of the reactors
  has nothing to do with it.
* **`0x1b` is on the BeagleBone's side of the multiplexer [files].** It
  answers whichever channel is selected, so the "external" temperature is
  one value for all reactors, taken next to the BeagleBone. It says nothing
  about a reactor or its culture.
* **Kernel.** The device runs a Chi.Bio build of Linux 4.19.94-ti-r61
  whose patch of the I2C driver shortens the timeout of a failed transfer
  from about 2 s to about 50 ms
  ([forum](https://chi.bio/forums/topic/frequent-connection-errors-and-communication-failures/page/2/)).
  Its source is not published. The HAL does not set `I2C_TIMEOUT`; the
  driver's own applies. Details: [kernel.md](kernel.md).

#### Resets and the state after a boot

* **Multiplexer reset.** P8_15 drives RESET through 10 kΩ in series, with no
  pull-up **[files]**. A reset deselects every channel. It frees the bus
  from a reactor that holds it; it cannot help while the power is cut, nor
  when the kernel driver has crashed. Cutting the power resets the
  multiplexer too, as it loses its supply **[inferred]**.
* **After a boot** the three pins are inputs **[device]** with nothing on
  the board to pull P8_15 or P8_17 up **[files]**. The processor's pads
  come out of reset pulled low **[files]**
  ([datasheet](https://www.ti.com/lit/ds/symlink/am3358.pdf)). So until the
  HAL has set them up, the power is off and the multiplexer is held in reset
  **[inferred]**.
* **Other lines.** P8_11, P8_15, P8_17 and the two I2C lines are the only
  signals between the BeagleBone and the control board **[files]**.

#### Control board versions

| | V1.1 | V1.2 |
|---|---|---|
| P8_17 | not connected; the latch input is fixed high | latch input |
| P8_15 | not connected; RESET is pulled high | RESET |
| Multiplexer and pull-ups | always powered | off while the power is cut |
| To recognise it | "Control Board V1.1" on the underside | "Control Board V1.2" on the underside; a six-pin chip (`Sw1`) next to P9 pins 1–4 |

The table is **[files]** (V1.1:
[BOM9.zip](https://chi.bio/wp-content/uploads/2019/09/BOM9.zip)). Since the
bus is dead while the power is cut, ours behaves like V1.2
**[inferred]**.

### 1.3 Processes and crates

| Crate | Contents |
|---|---|
| `chibio-api` | The contracts: `hal.rs` (traits `Controller`, `Reactor`, `HalAdmin`, DTOs, `HalError`, `HalConfig`), `safety.rs` (`SafetyConfig`, hard limits, legacy constants), `backend.rs` (`Backend`, `SlotBackend`, `BackendError`), `ids.rs` (`DeviceId`, `Slot`, `Output`, `PumpId`, `Resource`, `Band`), `fault.rs` (`FaultSpec`, `SimSnapshot`: the simulator's fault and ground-truth calls) |
| `chibio-hal-core` | The one implementation of everything above the chips, generic over a backend: `HalCore<B: Backend>`. Routing, scans, executors, leases, TTLs, envelope, interlock, fault state machine, watchdog policy |
| `chibio-hal` | The real backend (Linux I2C and GPIO, multiplexed bus, chip drivers), `FakeBus` for host tests, the server (`HalCore` on the command queue, `hal.sock` and `hal.ext.sock`) and the binaries `chibio-hal` and `chibio-hal-client` |
| `chibio-sim` | The simulator backend: physics on a clock and fault injection |
| `chibio-manager` | the HAL's table over tarpc for outside clients (`hal.json.sock`, forwarded on the command queue); the stack itself calls the HAL on the command queue (`chibio-cq`) |

Because the core is shared, the simulator enforces exactly the same leases,
TTLs, envelope and interlock as the real hardware. A backend provides only
raw per-chip operations.

```mermaid
flowchart TB
    subgraph clients["Clients (other processes)"]
        RP["chibio-reactor (one per device)"]
        SUP["chibio-supervisor"]
        MGR["chibio-manager"]
        CTL["chibioctl / chibio-hal-client"]
    end
    subgraph hal["chibio-hal process"]
        RPC["command-queue server: hal.sock, hal.ext.sock"]
        subgraph core["chibio-hal-core: HalCore"]
            ST["State: devices, slots, leases, outputs"]
            EX["Executors: one thread per slot"]
            SAFE["hal-safety: deadlines, leases, TTLs, interlock"]
            MAINT["hal-maint: bus recovery, re-probes, power cycle"]
            WD["hal-watchdog"]
        end
        BE["Backend / SlotBackend traits"]
    end
    REAL["RealBackend: bus, drivers, GPIO"]
    FAKE["FakeBus (host tests)"]
    SIM["SimBackend: physics, fault injection"]
    HW["I2C multiplexer and reactors"]

    RP --> RPC
    SUP --> RPC
    MGR --> RPC
    CTL --> RPC
    RPC --> ST
    RPC --> EX
    SAFE --> ST
    SAFE --> EX
    MAINT --> EX
    WD --> BE
    EX --> BE
    BE --> REAL
    BE --> SIM
    REAL --> HW
    REAL -. "in host tests" .-> FAKE
```

Who calls the HAL:

| Caller | Uses |
|---|---|
| reactor process | `Reactor` for its own device; `Controller::hal_info` for the safety configuration and the HAL's start time (a HAL restart) |
| supervisor | `Controller` (`scan` every 60 s by default, `health` as liveness poll), `HalAdmin` |
| manager | the outside clients' HAL calls, forwarded on `hal.ext.sock` (section 2.10 for the sequence numbers) |
| `chibio-hal-client` | diagnostics and tests, on `hal.ext.sock` directly |
| `chibioctl` | everything but `health`, for diagnostics, through the manager (`hal.json.sock`) |

The web service never talks to the HAL.

### 1.4 Start-up and shutdown of `chibio-hal`

Start-up with the real backend:

1. refuse to start if the legacy `app.py` (or gunicorn) is running;
2. take the hardware lock `/tmp/chibio-hw.lock` without waiting; refuse if
   it is held (section 10.5);
3. open `/dev/i2c-2`, keep its controller awake (below), and set up the GPIOs as the legacy start-up: make each
   pin an output driven low, in the order watchdog (then toggled once),
   multiplexer RESET (then high), D-latch (then high). This also resets the
   multiplexer (the pins' functions: section 1.2);
4. refuse if another HAL already answers on either socket;
5. start the core: validate the configuration, open the slots, start the
   watchdog thread, which first holds the pin low for
   `safety.powercycle_off_s` (3 s: a power cycle of every reactor, section
   8), then toggles it; wait `watchdog.boot_wait` (2 s) after that, start
   the executors and the safety and maintenance threads, run the initial
   scan;
6. bind `<socket-dir>/hal.sock` (the reactors and the supervisor) and
   `<socket-dir>/hal.ext.sock` (the manager's forwarding, which carries
   `chibioctl hal`, and `chibio-hal-client`) and serve them on the command
   queue.

**The I2C controller is kept awake** by writing `on` to its
`power/control` in sysfs; a failure is only logged. By default the kernel
switches the controller's clock off between transfers. If the interrupt of a
transfer that timed out is handled only after that, the driver accesses the
stopped controller and crashes (section 7.6). The setting stays until the
next boot.

The sockets therefore exist only once the HAL is ready. Every start-up
failure exits with code 1.

Shutdown on SIGTERM or SIGINT:

1. stop serving (close the sockets and every connection; the socket files
   go with them);
2. switch everything off on every reactor, then stop the safety,
   maintenance and watchdog threads and the executors;
3. drive the watchdog pin low; release the hardware lock; exit 0.

After step 2 nothing toggles the watchdog pin, so the reactors lose power:
the documented safe state. A second signal during shutdown exits at once
(`_exit(1)`). A panic in any thread named `hal-*` aborts the process, so a
HAL that no longer enforces TTLs or leases never keeps running; panics in
request handlers are caught per request. The panic hook aborts before any
write that can block: it logs the panic through `tracing`, which sends
it to journald without blocking (one datagram, `MSG_DONTWAIT`; dropped
if journald's queue is full), gives it 100 ms, and aborts; a stalled
journald can't hold a panicking `hal-safety` in its hook while the
watchdog keeps toggling. A
`hal-safety` that stops running without a panic (blocked, starved) is
caught by its heartbeat (section 8) and aborts the HAL the same way.

---

## 2. Interface

The interface is three Rust traits in `chibio_api::hal`. `HalCore`
implements them in-process; `chibio_cq::services::hal::HalClient`
implements them for other processes over the command queue (one method per
trait method, with the device as first argument where needed; the table is
in [rpc-methods.md](rpc-methods.md), "HAL"). `HalCore` also offers every
operation in a completion form (`…_then`, with an explicit deadline and a
callback), which the HAL's server uses so that no thread waits for a
slow reactor; the blocking trait methods wrap them.

### 2.1 Common rules

* **Blocking.** Every method blocks until the operation is done. In-process
  calls have no timeout of their own; over RPC every call has a deadline
  (section 2.9).
* **Thread-safe.** Any number of threads may call concurrently. Operations
  on one reactor run in order on its slot's executor and are atomic with
  respect to each other. Operations on different reactors run in parallel.
* **Routing.** Everything is addressed by `DeviceId`. A device that is not
  in any slot fails with `Absent`, a faulted one with `Faulted`.
* **Units.** Levels and duties are fractions in `[0, 1]`; temperatures in
  °C; durations are `Duration` (in JSON: seconds as floats inside DTOs,
  `{"secs", "nanos"}` for method arguments).
* **No silent clamping.** An out-of-range or non-finite argument fails with
  `InvalidArgument` and changes nothing.
* **Leases.** Actuator calls need a lease that covers every resource they
  touch (section 3). Sensor calls need none.

### 2.2 Identifiers

| Type | Values | String / JSON form |
|---|---|---|
| `DeviceId` | 1–64 characters of `[0-9A-Za-z_-]` | the raw ID, e.g. `"49163623021729157794"` |
| `Slot` | `M0`…`M7` | `"M0"`…`"M7"` |
| `Output` | 13 outputs: `LEDA`…`LEDI`, `UV`, `LASER650`, `STIR`, `HEAT` | those strings |
| `PumpId` | pumps 1–4 | JSON integer `1`…`4`; string `"PUMP1"`…`"PUMP4"` |
| `Direction` | `forward` (H-bridge In1 on), `reverse` (In2 on) | `"forward"`, `"reverse"` |
| `Resource` | the 17 leasable actuators: every `Output` and every pump | an `Output` string or `"PUMP1"`…`"PUMP4"` |
| `Band` | AS7341 channels | `"nm410"`, `"nm440"`, `"nm470"`, `"nm510"`, `"nm550"`, `"nm583"`, `"nm620"`, `"nm670"`, `"CLEAR"`, `"NIR"`, `"DARK"` |
| `LeaseId` | opaque `u64`; ids start from a random value in each HAL process | integer |
| `ActionTag` | `u64` chosen by the client for a timed action | integer |

LED wavelengths (legacy): A 395 nm, B 457, C 500, D 523, E 595, F 623,
G 6500 K white, H 600, I 550. Which LEDs are populated depends on the LED
board version; the HAL accepts all nine on every board, as legacy did. Two
output classes matter for measurements: *optical* outputs (LEDs, UV, laser)
can contaminate a reading; *illumination* outputs (LEDs and laser, not UV)
may be used as measurement light.

### 2.3 `Controller`: device-level operations

| Operation | Effect | Errors |
|---|---|---|
| `devices() -> Vec<DeviceSummary>` | The devices in a slot, one `DeviceSummary` per slot, ordered by slot (a duplicate id in each of its slots, a jammed slot with the device it had). No bus traffic | — |
| `reactor(id) -> Reactor` | A handle for `id`. Never fails; cheap. Over RPC this is client-side only | — |
| `scan() -> Vec<DeviceSummary>` | Probes all slots, reads IDs, updates the routing table and initialises reactors that are new, moved or not Ready (section 7.3). Runs on `hal-maint`; concurrent calls share one scan. Takes up to a few seconds. Returns the devices in a slot afterwards | `Unavailable` (shutting down, or paused: section 7.7) |
| `health() -> HalHealth` | Health of the HAL. No bus traffic | — |
| `hal_info() -> HalInfo` | What the HAL is: backend, version, start time, safety limits. Static | — |

`ReactorInfo`: `device_id`, `slot` (`None` while `Absent`; informational),
`state`, `led_version` (`v1`/`v2`), `boot_epoch`, `leases` (id, holder,
resources, `expires_in`), `outputs` (the non-zero ones: level,
`ttl_remaining`, `spinning_up`), `pumps` (running: direction, `remaining`),
`pulses` (running: level, `remaining`), `heater_lock`,
`consecutive_failures`, `last_ok`.

`DeviceSummary`: `device_id`, `slot`, `state` (`ready`/`absent`/`faulted`;
the fault's reason is in `info`), `led_version`.

`HalHealth`: `healthy` (section 8), `bus` (`state` =
`ok`/`degraded`/`fault`, `mux_resets`, `transient_errors`,
`failed_bursts`, `unusable_for`, `last_error`) and `watchdog` (`enabled`,
`kicking`, `kicks`, `stopped_reason`), both always set, and `slots`
(per slot its `SlotContent` and, only while its executor is stuck,
`stuck` with `current_op`, `busy_for` and `queue_len`). One reply, about
0.6 KB.

`HalInfo`: `backend` (`real`/`sim`), `version`, `started_at` (a changed
value means the HAL restarted), `safety` (the active `SafetyConfig`).

Texts (`last_error`, `stopped_reason`, a slot's `detail`, a fault's
detail, error messages) are cut to `MAX_EVENT_TEXT` (1 KiB) where they are
made.

`boot_epoch` counts the chip initialisations of a device within one HAL
process, starting at 1. It is not persistent: clients compare for
inequality. A changed value means all outputs of the reactor are off and
must be re-applied (section 7.4).

### 2.4 `Reactor`: operations on one device

| Operation | Effect | Errors (besides `Absent`, `Faulted`, `Unavailable`) |
|---|---|---|
| `info()` | Current `ReactorInfo`, no bus traffic. Works for `Absent` and `Faulted` devices | `Absent` only for a never-seen device |
| `acquire(holder, resources, duration)` | Leases `resources` for `holder`. All or nothing. Returns `LeaseGrant {lease, duration, boot_epoch}` | `LeaseConflict`, `InvalidArgument` |
| `renew(lease, duration)` | Extends the lease to `duration` from now, then checks the reactor for power loss and re-initialises it if needed (section 7.4). Returns `LeaseGrant` with the current `boot_epoch` | `LeaseExpired`, `InvalidArgument`, `Bus` |
| `release(lease)` | Ends the lease; its resources go to their safe values. Waits until that is written | `LeaseExpired` (harmless: an expired lease is still cleaned up) |
| `set_outputs(lease, levels, ttl)` | Sets output levels. Validated as a whole before anything is written, then applied in order. `ttl` applies to every output of the call (sections 3, 4) | `LeaseExpired`, `NotLeased`, `InvalidArgument`, `HeaterLocked`, `Bus` |
| `run_pump(lease, pump, direction, duration, tag, deadline)` | Timed action: starts the pump and stops it after `duration` (section 2.7); not started once `deadline` has passed (`Timeout`). `duration = 0` stops it (no deadline) | `LeaseExpired`, `NotLeased`, `InvalidArgument`, `Bus` |
| `pulse(lease, output, level, duration, tag, deadline)` | Timed action: sets an LED, UV or laser output to `level` and back to 0 after `duration` (section 2.7); not started once `deadline` has passed (`Timeout`) | `LeaseExpired`, `NotLeased`, `InvalidArgument`, `Bus` |
| `stop_pumps(lease)` | Stops every pump covered by the lease at once | `LeaseExpired`, `Bus` |
| `wait_events(after_seq, max_wait)` | Long poll for completions of tagged timed actions (section 2.8), as many per answer as fit one message (the rest with the next call, at once). Works for any known device | `InvalidArgument` (`max_wait` > 30 s) |
| `read_temperatures()` | Reads the three thermometers (about 10 ms); `external` is the control board's, the same for every reactor (section 1.2). A thermometer that fails reads as absent; the call fails with `Bus` only if all three fail. If the internal one fails while the IR one answers, the device is faulted (`internal_thermometer`, 7.2). A good IR read also feeds the interlock | `Bus`, `Faulted` |
| `measure_spectrum(request)` | Atomic spectrometer measurement with optional illumination (section 6) | `InvalidArgument`, `Bus` |

`set_outputs` details:

* `levels` is non-empty and names each output at most once. Levels are
  finite and in `[0, 1]`; `HEAT ≤ max_heater_duty`; `STIR ≤ max_stir`.
* `HEAT > 0` and `UV > 0` require a TTL of at most `max_heat_ttl` /
  `max_uv_ttl`. For other outputs the TTL is optional and uncapped. A TTL
  of 0 is invalid.
* A later `set_outputs` of the same output replaces its TTL. Level 0 clears
  it. Renewing a TTL means setting the output again.
* `HEAT > 0` while the heater is locked fails with `HeaterLocked` and
  applies nothing of the call. `HEAT = 0` always succeeds.
* `STIR` going from 0 to a positive level starts the spin-up sequence
  (section 4.3); the call returns after the first step.
* If a write fails part-way, the outputs written before it stay applied and
  the failed one is retried towards its desired value by the safety pass.
  A switch-off is never dropped: every level-0 item that was not applied
  (the failed one and those after it) becomes off in the bookkeeping
  anyway, so the safety pass retries the 0 and never re-writes the old
  level; the call still fails. The same holds for `run_pump` with
  duration 0.

`Temperatures`: `internal`, `external`, `ir` (each `None` if that sensor
failed) and `ir_glitch`. An IR reading above 100 °C is discarded and the
previous good value is returned with `ir_glitch = true`, as the legacy
`MeasureTemp` did (the sensor sometimes returns about 1000 °C on a bad
read).

### 2.5 `HalAdmin`: privileged operations

For the supervisor and `chibioctl` (through the manager). Reactor processes and scripts never
call these.

| Operation | Effect | Errors |
|---|---|---|
| `force_release(device, holder_prefix) -> u32` | Releases the device's leases (all, or those whose holder starts with the prefix) and safes their resources. Returns the count. Used before a reactor process is respawned | `Absent` |
| `all_off(device)` | Drops all leases of the device and switches every output and pump off | `Absent`, `Bus`, `Unavailable` (paused) |
| `all_off_everywhere()` | The same for every present reactor | `Bus`, `Unavailable` |
| `reset_fault(device) -> ReactorInfo` | Probes and re-initialises a `Faulted` device now (also a quarantined slot, ignoring its back-off). No effect on a Ready device | `Faulted` (still unhealthy), `Absent` |
| `reset_heater_lock(device)` | Takes a fresh IR reading and clears the heater lock if the clearing condition holds (section 5.4). No effect without a lock | `HeaterLocked` (condition does not hold; nothing changed) |
| `reprobe_slot(slot) -> SlotStatus` | Runs the scan steps for one slot now, even if it is quarantined | `InvalidArgument` (slot not served) |
| `sim_set_od(device, od)` | Simulator only: sets the true culture density (0–10) of the simulated vial | `InvalidArgument` (real backend, or out of range), `Absent` |
| `fault_inject(spec) -> FaultId` | Simulator only (`mutate`): installs a fault (`chibio_api::fault::FaultSpec`: target, kind, schedule) in the simulated hardware | `InvalidArgument` (real backend, or an invalid spec) |
| `fault_clear(id: Option<FaultId>) -> u32` | Simulator only (`mutate`): removes one fault, or all (`None`); returns how many were removed (0 for an unknown ID, not an error) | `InvalidArgument` (real backend) |
| `fault_list() -> Vec<ActiveFault>` | Simulator only (`read`): the installed faults with their phase (`pending`, `active`, `idle`, `finished`) and hit count | `InvalidArgument` (real backend) |
| `sim_snapshot(device) -> SimSnapshot` | Simulator only (`read`): the ground truth of the simulated reactor (true OD and temperatures, outputs, pump on-times, powered), whatever the sensors report | `InvalidArgument` (real backend), `Absent` |

The fault calls do not change `HalHealth`. `chibioctl fault` and `chibioctl
sim snapshot` are the command-line form (section 11.2).

### 2.6 Errors

`HalError`, serialised as `{"kind": "...", ...}`:

| Kind | Meaning | What the client does |
|---|---|---|
| `absent {device_id}` | The device is in no slot, or was never seen | wait for a scan to find it |
| `faulted {device_id, reason}` | The device is `Faulted` | wait for recovery (section 7.2) |
| `lease_conflict {resource, holder}` | A requested resource is held by another live lease | — |
| `lease_expired {lease}` | The lease id is not valid any more: expired, released, force-released, dropped by a fault, or from a previous HAL process | re-acquire and re-apply |
| `not_leased {lease, resource}` | The lease is valid but does not cover the resource | — |
| `invalid_argument {message}` | Outside the envelope or malformed. Nothing changed | fix the request |
| `heater_locked {reason}` | `HEAT > 0` while the interlock has locked the heater | wait; the lock clears by itself |
| `bus {message}` | An I2C operation failed after retries, or a PWM read-back mismatched. Counts towards the failure counter | retry later |
| `unavailable {message}` | The HAL or the transport is not reachable, is shutting down, or bus traffic is paused. Outcome unknown | re-read state, retry |
| `timeout {message}` | The call's deadline expired. Outcome unknown | re-read state |
| `internal {message}` | A bug or unexpected internal condition | report |

`Timeout` and `Unavailable` mean the outcome is unknown. Clients re-read
state (`info`) rather than repeat blindly; the RPC client never retries a
call on its own.

### 2.7 Timed actions

`run_pump` and `pulse` switch something on and let the HAL switch it off.
The client does not time the off: a dose must not depend on the latency of
a second RPC.

| | `run_pump` | `pulse` |
|---|---|---|
| Resources | `PUMP1`…`PUMP4` | `LEDA`…`LEDI`, `UV`, `LASER650` (not `STIR`, not `HEAT`) |
| Duration | `0 ≤ duration ≤ max_pump_run` (300 s); 0 stops | `0 < duration ≤ max_pulse` (3600 s) |
| Level | full on, forward or reverse | `0 < level ≤ 1` |
| Returns | once the pump is started | once the output is on |
| Timed from | the end of the write that switched it on | the same |
| Replaced by | a new `run_pump` of the same pump (new direction and remaining time) | a new `pulse` or `set_outputs` of the same output |
| Stopped by | `run_pump(.., 0)`, `stop_pumps` | `set_outputs(level 0)` |

* **Precise stop.** The safety thread sleeps until the earliest pump end,
  pulse end or spin-up step and queues the stop at the front of the slot's
  executor queue. Normally the output is off a few milliseconds after its
  deadline. If a spectrum measurement is running on the same reactor, the
  stop runs between two shots, so the worst case is the remainder of one
  shot (about 0.2–0.9 s, section 6) plus one retry of that shot.
* **Lease.** A timed action needs a lease covering its resource. Losing the
  lease switches it off at once.
* **UV pulses** are not subject to `max_uv_ttl`: the pulse's own deadline
  bounds it.
* **Completion.** With a `tag`, the end of the action is recorded as an
  `ActionCompletion` (section 2.8). A tag with `duration = 0` is accepted
  and ignored.
* **Never repeated.** The HAL never re-issues an action, and a request
  whose deadline passed before it started is not executed (`Timeout`), so
  a dose cannot be applied twice by the HAL. The reactor's adapters send
  a script's action with the start's own deadline (10 s from the script's
  request, design.md 6.5) instead of the default, and the HAL is the only
  one to enforce it: the adapters send the request even if it is late
  (the HAL refuses it) and wait for the HAL's answer, however late,
  rather than time the call out themselves. So a `Timeout` always means
  the action was not started, and an action started in time is reported
  as started; only a connection lost while the request is out
  (`Unavailable`) leaves the outcome unknown. The adapters also drop
  the connection themselves when their HAL poll finds the HAL hung
  (three failed polls, design.md 6.5): a start out on it then fails
  with `Unavailable` (the HAL may still start it when it answers again,
  if its deadline has not passed by then).
* **The start's deadline** is an argument of `run_pump` and `pulse`: the
  time from the call (the caller computes it on its own clock). Over the
  command queue it is the request's deadline; the HAL core checks it when
  the start's turn on the device's executor comes, for an in-process
  caller too (anchored on the core's clock when the call is made: a core
  on a virtual clock, in tests and the simulation, judges it in virtual
  time, as its in-process callers computed it). A caller without a
  deadline of its own passes the request's default (30 s,
  `DEFAULT_START_DEADLINE`). A stop (`run_pump` with duration 0) has
  none.

### 2.8 Events and `wait_events`

The HAL has no server push. The only events are the completions of tagged
timed actions, fetched with the long poll `wait_events`.

`wait_events(after_seq, max_wait)` returns as soon as the device has
completions with `seq > after_seq`, or after `max_wait` (at most 30 s; 0 is
a plain read) with an empty list. Result: `ActionEvents {instance_id,
events, truncated}`. `events` holds the oldest completions after
`after_seq`, as many as fit one message by an upper bound of each one's
encoded size (`ActionCompletion::size_bound`: its JSON length plus 8
bytes per number), at least one; the caller continues after the last
`seq`. A completion too large for a reply on its own (it can't happen:
it has no free text) is dropped when it is recorded, with an error in
the log.

`ActionCompletion`:

| Field | Meaning |
|---|---|
| `seq` | Per device, from 1, increasing by 1 |
| `tag` | The client's tag |
| `action` | `{"kind": "pump", "pump", "direction"}` or `{"kind": "pulse", "output", "level"}` |
| `requested` | The duration asked for (s) |
| `ran` | The actual on-time: end of the start write to end of the stop write (s). Shows any lateness |
| `age` | Time since it stopped, computed when the reply is built (s) |
| `reason` | Why it ended (below) |

| `reason` | Cause |
|---|---|
| `completed` | Ran to its deadline |
| `replaced` | A new `run_pump` / `pulse` / `set_outputs` of the same pump or output |
| `stopped` | `run_pump(.., 0)`, `stop_pumps`, `set_outputs(level 0)` |
| `lease_lost` | The lease expired or was released |
| `fault` | The device became `Faulted` or `Absent`, or a HAL safety action switched it off (`all_off`, watchdog pause, re-initialisation) |

* A completion is recorded when the stop has actually been applied (the off
  write returned), so `ran` is the true on-time. Where the HAL drops its
  bookkeeping without a separate write (fault, `Absent`, pause, all-off),
  it is recorded when that path has finished.
* The HAL keeps the last 1024 completions per device. `truncated` is set if
  completions after `after_seq` were already dropped.
* `instance_id` is random per HAL process. A change means the HAL
  restarted: its sequence numbers start over and everything was switched
  off. The client then ends every action it had in flight.
* A poller that gets `Unavailable` or `Timeout` polls again with the same
  `after_seq`; nothing is lost while the HAL keeps running. During HAL
  shutdown the poll returns `Unavailable` at once.
* One poller per reactor process is the intended use. Each poll occupies
  one server thread for its duration.

### 2.9 Deadlines over RPC

Every RPC call carries a deadline. Deadlines are not a safety mechanism:
the HAL keeps outputs safe by itself. A deadline only frees a caller from a
component that hangs, so the defaults are generous and never fire on a HAL
that is merely slow.

| Calls | Default deadline | If the deadline passes before the operation starts |
|---|---|---|
| `scan`, `reset_fault`, `reprobe_slot` | 60 s | not executed (`Timeout`) |
| `wait_events` | `max_wait` + 10 s | not executed |
| `release`, `stop_pumps`, `force_release`, `all_off`, `all_off_everywhere`, `set_outputs` with all levels 0, `run_pump` with duration 0 | 30 s | **executed anyway** (safety operations) |
| everything else | 30 s | not executed |

* Safety operations are never abandoned.
* A caller that must not wait (the reactor's adapters thread, design.md
  6.5) sends its calls as split calls with the same deadlines. A safety
  operation it cannot send (no connection within the connect timeout of
  1 s, rather than the blocking client's whole deadline) counts as an
  unknown outcome and is sent again at the thread's next step (its next
  wake); for 1 s after a failed send every call fails at once with the
  same error instead of connecting again (so a step stays short while the
  HAL is replaced). A release is tried at most 5 times; a lease not
  released expires by itself.
* A HAL found hung (three failed polls of the reactor process) gets its
  connection dropped by the caller (design.md 6.5), like a lost one:
  what was out on it is an unknown outcome. Nothing at the HAL is tied
  to a connection. The requests the HAL had not read yet are still read
  and dispatched when it runs again, by the rules above (one past its
  deadline does not run, a safety operation does; a delayed switch-on is
  refused by its `seq` if a later request was applied, 2.10); the
  answers are discarded with the connection. An `acquire` among them is
  granted as any other: the caller never learns the lease (as after an
  acquire that timed out) and must find it by its holder (3.3).
* No thread waits for a reactor: the server starts the operation in its
  completion form and the executor (or `hal-maint`, or the event hub)
  answers when it is done. A slow or stuck reactor holds up only its own
  slot's queue.
* For the other operations the deadline travels into the core as an
  argument: a request already past it is refused (`expired`); a job that
  reaches the front of its executor queue after it does not run
  (`Timeout`). A request the client has given up on can therefore not act
  later.
* Once an operation has started it completes; the client just gets
  `Timeout`.

Transport, flow control and error mapping are described in
[design.md](design.md), "Communication", and
[rpc-methods.md](rpc-methods.md).

### 2.10 Sequence numbers and the lease-holder check

Output requests over the command queue (`set_outputs`, `run_pump`,
`pulse`, `stop_pumps`) carry a per-lease sequence number `seq`, counted
from 1 by the client. The HAL keeps the highest number applied per lease
and checks a request's number when its job starts (where the order of the
jobs is fixed):

* a switch-on whose number is lower than the highest applied is refused
  as `stale` without being applied (the caller sees `Timeout`); one with
  a higher number is applied and raises the highest number;
* a switch-off (`set_outputs` with all levels 0, `run_pump` with duration
  0, `stop_pumps`) is applied whatever its number and raises the highest
  number to the larger of the two, so an older switch-on that arrives
  after it is still refused. `release` carries no number and is always
  applied. `pulse` is a switch-on;
* `seq` 0 means no number: never refused, and it doesn't change the
  highest number. In-process callers (the blocking trait methods) send 0;
* the number is forgotten with the lease.

This keeps a switch-on that was delayed (a stopped HAL, a full socket
buffer, a request the client already gave up on) from overriding a later
switch-off sent on another connection.

**The lease-holder check.** The numbers only order requests if every
holder of a lease sends its output requests from serialised senders with
one counter. The reactor process does (its adapters, serialised per
device; one `HalClient`, whose clones share the counters);
`chibio-hal-client` sends one call at a time. The manager's ordinary and
urgent connections are not ordered against each other, so it forwards
outside clients' output requests (`set_outputs`, `run_pump`, `pulse`,
`stop_pumps` on `hal.json.sock`) with `seq` 0: for those the HAL checks
nothing. `chibioctl hal` sends none of them (its only output command,
`all-off`, carries no number).

---

## 3. Leases and TTLs

**Why.** Legacy left an output at its last value for ever if the thread
that drove it died. Leases and TTLs bound how long anything stays on once
its client stops looking after it, without the HAL knowing anything about
the client.

### 3.1 Leases

A lease gives one holder the exclusive right to drive a set of resources
for a limited time.

| Rule | Value |
|---|---|
| Scope | a set of `Resource`s of one device, non-empty, no duplicates |
| Holder | free text, 1–64 bytes of printable characters, e.g. `"<device-id>/thermostat"`; used in errors, in `info`'s lease list and for `force_release` by prefix. The HAL does not compare holders: two leases of the same holder conflict like any two |
| Duration | `[min_lease, max_lease]` = 1–120 s; 30 s recommended (`default_lease`); clients renew at a third of it |
| Conflict | `acquire` fails with `LeaseConflict` if any resource is held by another live lease; nothing is granted |
| Expiry, `release`, `force_release` | the lease's resources go to their safe value at once: outputs to 0 (a stirrer spin-up is cancelled), running pumps and pulses stop |
| Device becomes `Faulted` | its leases are dropped |
| Device becomes `Absent`, or is re-initialised | its leases are kept and expire normally; the outputs are off |
| HAL restart | all leases are gone; old ids fail with `LeaseExpired` |

Leases are taken per resource, not per reactor. A control loop leases
exactly what it drives: the thermostat `{HEAT}`, the dilution cycle the
pumps and the stirrer, a light program one LED. When one loop hangs, only
its resources are switched off; the other loops on the same reactor carry
on.

Lease expiry is checked every `safety_tick` (250 ms). The resulting off
writes go to the front of the slot's executor queue.

### 3.2 TTLs

A TTL is a deadline on one output, independent of the lease: when it runs
out, the HAL sets that output to 0. The lease stays.

| Output | TTL |
|---|---|
| `HEAT > 0` | **mandatory**, at most `max_heat_ttl` (120 s) |
| `UV > 0` | **mandatory**, at most `max_uv_ttl` (120 s) |
| LEDs, `LASER650`, `STIR` | optional, uncapped |
| Pumps | no steady state at all: only `run_pump` with a duration of at most `max_pump_run` (300 s) |

The heater and UV get mandatory TTLs because they are the outputs that do
damage when left on: the heater can burn out its element, UV kills the
culture. Pumps can flood the vessel, hence the run cap.

### 3.3 Who holds what

The HAL does not prescribe how clients use leases. The reactor process
does it as follows (details in [design.md](design.md), "Reactor process"):

* one lease per owner (a script or a manual session) and device, 30 s,
  renewed every 10 s; holder `"<device-id>@<tag>/<owner>"`, the tag
  random per reactor process, so no other process (another reactor
  process for the device, a manual `chibioctl` session) ever has the
  same holder;
* a lease the reactor process does not hold but whose holder carries its
  tag (listed in `info`, its HAL poll every 2 s) is its own, from an
  `acquire` whose answer it never got (a timeout, a dropped or lost
  connection): it releases it, unless an acquire of that holder is still
  out. Without that its re-acquire would get `LeaseConflict` from its
  own orphan until the orphan expires (up to 30 s, the outputs off);
* heater and UV TTL = `min(cap, 30 s)`, refreshed with every lease renewal;
* renewal continues only while the owner is healthy. A failed or hung
  script loses its ownership, the renewals stop, and the HAL switches its
  outputs off.

### 3.4 Worst case when a client dies

| Output | Stays on for at most |
|---|---|
| Heater, UV | the remaining TTL (≤ 120 s; with the reactor process 30 s) |
| Pump | the remaining run (≤ 300 s) |
| Pulse | its remaining duration, or until the lease expires if that is sooner |
| Everything else | until the lease expires (≤ 120 s; with the reactor process 30 s) |

Add up to 250 ms for the safety tick plus the executor latency of section
2.7.

---

## 4. Safety limits and actuator envelope

### 4.1 Safety limits

`SafetyConfig` is the `[safety]` table of the HAL configuration file.

| Field | Default | Hard limit |
|---|---|---|
| `heater_cutoff_c` | 70 | > 65 (the set-point cap), ≤ 70 |
| `cutoff_clear_margin_c` | 2 | > 0 |
| `interlock_read_interval` | 2 s | (0, 2 s] |
| `overtemp_reads` | 3 | ≥ 1 |
| `max_heater_duty` | 1.0 | (0, 1] |
| `max_stir` | 1.0 | (0, 1] |
| `max_pump_run` | 300 s | (0, 300 s] |
| `max_pulse` | 3600 s | (0, 86 400 s] |
| `max_heat_ttl` | 120 s | (0, 120 s] |
| `max_uv_ttl` | 120 s | (0, 120 s] |
| `default_lease` / `min_lease` / `max_lease` | 30 / 1 / 120 s | `0 < min ≤ default ≤ max ≤ 120 s` |
| `powercycle_off_s` | 3 s | (0, 30 s] |

* A file may set only some fields; the others keep their defaults.
  Unknown keys are errors.
* A configuration can only be tighter than the hard limits. The HAL
  validates it at start-up and **refuses to start** with an invalid one.
* The HAL logs the configuration at start-up and reports it in
  `HalInfo::safety`.

The other top-level keys of the configuration file (`HalConfig`; durations
in seconds):

| Key | Default | Meaning |
|---|---|---|
| `safety_tick` | 0.25 | period of the safety thread's backstop tick |
| `fault_after_failures` | 5 | consecutive failed operations before a reactor is `Faulted` |
| `executor_stuck_after` | 5 | an executor without progress for this long makes the HAL unhealthy |
| `bus_fault_after` | 10 | bus unusable for longer than this is a bus fault |
| `i2c_retries` | 3 | retries of a failed I2C burst |
| `i2c_backoff` | 0.01 | back-off before retry *n* is `i2c_backoff × 2^(n-1)`: 10, 20, 40 ms |
| `auto_scan` | none | period of scans started by the HAL itself (the supervisor scans instead) |
| `[watchdog]` `enabled`, `high`, `low`, `boot_wait` | true, 0.05, 0.15, 2 | section 8 |

```toml
# hal.toml: tightened limits
fault_after_failures = 5

[safety]
max_stir = 0.5
```

**The setpoint cap is enforced above the HAL.** The HAL has no notion of
setpoints. The variable store of the reactor process limits every variable
with the role `temperature_setpoint` to 0–65 °C (legacy: 0–50 °C), for
scripts and for the API alike ([design.md](design.md), "Safety"). These
limits are hard-coded (`MIN_SETPOINT_C` and `MAX_SETPOINT_C` in
`chibio-api`): they are what we think the device can handle, and cannot be
configured. The HAL's own guard is the cut-off (section 5).

### 4.2 Actuator envelope

Out-of-range values are rejected with `InvalidArgument`, never clamped.
Non-finite values are always rejected.

| Output | Range and rule | Hardware | Legacy source |
|---|---|---|---|
| LEDs `LEDA`…`LEDI` | level ∈ [0, 1]; TTL optional; pulse ≤ `max_pulse` | PCA9685 `0x60`, ≈ 1526 Hz | `setPWM` |
| `UV` | level ∈ [0, 1]; TTL mandatory ≤ `max_uv_ttl`; pulse ≤ `max_pulse`; not usable as measurement light | PCA9685 `0x60` | `setPWM` |
| `STIR` | level ∈ [0, `max_stir`]; spin-up when starting (4.3); no pulse | PCA9685 `0x60` | `SetOutput('Stir')` |
| `HEAT` | level ∈ [0, `max_heater_duty`]; TTL mandatory ≤ `max_heat_ttl`; thermal interlock (5); no pulse | PCA9685 `0x60` | `setPWM` |
| `LASER650` | level ∈ [0, 1]; DAC code = `int(level × 0.303 × 4095.9)`; TTL optional; pulse ≤ `max_pulse` | DAC `0x48` | `SetOutput('LASER650')` |
| Pumps 1–4 | full on or off only: forward = In1 1 / In2 0, reverse = In1 0 / In2 1, off = 0 / 0; a run ≤ `max_pump_run` | PCA9685 `0x61`, ≈ 200 Hz | `PumpModulation` |

Fixed in the drivers, not reachable through any API or configuration:

* **PWM register values.** `OFF = int(level × 4095.99)`, `ON = 0`. Writes
  to the reactor chip are read back and compared; writes to the pump board
  are repeated instead, as in legacy.
* **PWM frequencies.** Reactor PCA9685 prescale `0x03` (≈ 1526 Hz), pump
  board prescale `0x1e` (≈ 200 Hz). The actuators were designed for these.
* **Laser scaling.** `sf = 0.303` limits the laser diode current. There is
  no call that takes a raw DAC code.
* **Chip set-up.** MODE1 `0x10` (sleep, all-call off), `0x04 = 0xe6`
  (sub-address 3 moved off the multiplexer's `0x74`), prescale, wake.

Running a pump for a share of the time, as legacy's `PumpModulation` did, is
up to the scripts (`run_pump` calls). The virtual white LED "LEDV" of
legacy (LEDB and LEDI mixed with `ScaleFactor` 0.4) is also built above the
HAL.

There are no rate limits beyond these: the HAL does not limit how often an
output changes.

### 4.3 Stirrer spin-up

A stir bar at rest does not catch at a low duty. When `STIR` goes from 0 to
a target `t > 0`, the HAL runs the legacy sequence
(`safety::stir_spinup`):

| Step | Level | Hold | Condition |
|---|---|---|---|
| 1 | 1.0 | 1.5 s | always |
| 2 | 0.5 | 0.75 s | `t > 0.4` |
| 3 | 0.7 | 0.75 s | `t > 0.8` |
| then | `t` | | |

* `set_outputs` returns after the first step is written. The safety thread
  times the later steps and queues them on the executor, so the executor is
  not blocked for the sequence.
* Each hold is timed from the end of the write of its own step, and steps
  are applied one at a time, so no level is skipped when the executor is
  late.
* A new `STIR` level during spin-up replaces the final target; 0 stops at
  once; a lease expiry or TTL cancels the sequence.
* Changing the level of a running stirrer is applied directly. Legacy
  re-ran the spin-up on every change, as a side effect of restarting any
  output whose level changes; this is a deliberate difference: a spinning
  bar needs no kick.
* After a re-initialisation the stirrer counts as stopped, so re-applying
  its level runs the spin-up again.

---

## 5. Thermal interlock

**Why.** The TTL bounds heating by a client that died. It does not bound
heating by a client that is alive and wrong. The interlock is the HAL's
independent guard against over-temperature, per reactor, below every script
and lease.

### 5.1 Monitoring

While a reactor's `HEAT` level is above 0, or its switch-off is not
confirmed yet (the 0 is still to be written, e.g. after a failed write),
the safety thread has the
reactor's executor read the IR thermometer whenever the last read attempt
is at least `interlock_read_interval` (2 s) old. So the reads, and a trip,
go on until the heater's off is confirmed. Reads made by
`read_temperatures` count too. Every read attempt is classified:

| Result | Classification |
|---|---|
| backend error or non-finite value | failed |
| value above 100 °C | glitch (the legacy filter), treated as failed |
| anything else | good |

### 5.2 Trip

There is exactly one trip condition: **`overtemp_reads` (3) consecutive
good reads above `heater_cutoff_c` while `HEAT > 0`.**

* A good read at or below the cut-off resets the count. Failed and glitch
  reads neither count nor reset.
* Three in a row guards against one fluke reading switching the heater off.
  At a 2 s interval a real over-temperature trips 4–6 s after the cut-off
  is crossed.
* **A trip** sets the desired `HEAT` level to 0 at once (the off write goes
  to the front of the executor queue) and **locks** the heater with the
  reason `over_temperature {ir_c, cutoff_c}`.
* **Pre-heat check.** `set_outputs(HEAT > 0)` applies the same rule before
  switching on: if the last three good reads were above the cut-off and the
  latest is younger than 30 s, the call trips and fails with
  `HeaterLocked`.

The HAL deliberately does **not** judge missing, stale or implausible
readings. The heater PWM is generated in hardware: a duty that was safe a
minute ago stays safe, and the TTL still ends it. Handling a broken sensor
is the thermostat script's job: without a usable IR reading it lowers its
duty step by step to 0 ([controlscripts.md](controlscripts.md), "The
standard scripts"). Tripping on missing reads would lock a healthy heater
whenever the bus is busy. A failed interlock read also does not count
towards the reactor's failure counter, so a dead IR chip alone does not
fault the device.

### 5.3 While locked

* `set_outputs` with `HEAT > 0` fails with `HeaterLocked {reason}` and
  applies nothing of that call. `HEAT = 0` always succeeds.
* `ReactorInfo::heater_lock` reports the reason and the time of the trip.
  The reactor process turns a change there into a `heater_locked` /
  `heater_unlocked` record.
* The HAL keeps reading the IR temperature every 2 s to evaluate the
  clearing condition, for 10 minutes after the trip; afterwards only reads
  made by `read_temperatures` count.

### 5.4 Clearing

* The lock clears as soon as a good read is below `heater_cutoff_c −
  cutoff_clear_margin_c` (68 °C by default).
* There is no latch: however often the interlock trips, it clears this way.
* `HalAdmin::reset_heater_lock` is rarely needed. It takes a fresh reading
  and clears the lock if the clearing condition holds; otherwise it fails
  with `HeaterLocked` and changes nothing.
* A HAL restart forgets locks. The TTL and the pre-heat check still apply.

### 5.5 Duty cap

`set_outputs(HEAT, x)` with `x > max_heater_duty` fails with
`InvalidArgument`. The default is 1.0 as in legacy; a configuration can
lower it.

---

## 6. Atomic measurements

**Why.** In legacy, a measurement was several separate bus transactions
(switch the light on, configure the spectrometer, wait, read, switch off)
that other threads could interleave with. One loop could contaminate
another loop's reading, or leave a light on.

`measure_spectrum(request)` runs as one job on the reactor's executor.

`SpectrumRequest`:

| Field | Rule |
|---|---|
| `bands` | 1–11 distinct bands |
| `gain` | 0–10 (AS7341 `AGAIN`: 0.5×, 1×, 2×, … 512×) |
| `steps` | 0–255 integration steps |
| `illumination` | distinct LED or laser outputs with levels in [0, 1]; may be empty |
| `exclusive_optics` | if set, every other optical output (LEDs, UV, laser) is dark during the measurement |

Sequence:

1. Plan the changes: the requested illumination and, with
   `exclusive_optics`, a 0 for every other optical output that is on now
   (including outputs held by other leases).
2. Write the changes.
3. Take the shots. The AS7341 has six ADCs, so a request of more than six
   bands is taken in consecutive shots of up to six bands, in request
   order, under the same illumination.
4. Restore every changed output to its **current desired level**, also when
   the measurement failed. An output whose TTL or lease expired during the
   measurement is therefore restored to 0, not to its old level.

No lease is needed; lease holders see the measurement only as a brief
interruption of their light. Result: `Spectrum {readings (band, counts),
gain, steps, saturated, slot, boot_epoch}`; `saturated` is set if any ADC
read 65535.

One shot (driver `as7341`, following the legacy `GetLight`): configure the
SMUX that routes photodiodes to ADCs, start the measurement, wait `(steps +
1) × 2.8 ms + 0.2 s` (the legacy integration wait: 0.23 s at 10 steps,
0.92 s at 255), read the six counts. The wait happens outside the bus lock,
so other reactors use the bus meanwhile.

* **Retry.** A failed shot is retried once with a power-cycle of the chip,
  as in legacy. After that the call fails with `Bus`. Unlike legacy, it
  never returns fake "unity" values: a failed measurement is an error.
* **Urgent work between shots.** Between two shots the job runs the safety
  passes that are waiting (pump stops, spin-up steps, safe-off writes). A
  single shot cannot be interrupted.
* **After a jam or multiplexer error** the job makes no further call on the
  slot; outputs that still need restoring are left to the safety pass.

The LED board detection inside chip initialisation (section 7.4) uses the
same shot.

---

## 7. Faults and recovery

**Why.** In legacy, any persistent bus problem ended in the whole process
exiting, which stopped every reactor. The typical failure, moisture on one
reactor's connector, jams the shared bus and took down all eight. The fault
model here confines a failing reactor to its slot and reserves global
action for faults that really are global.

### 7.1 Error classes

The real backend runs every access as a *burst*: take the bus lock, select
the slot's channel, verify the selection by reading the multiplexer back,
transfer, deselect, release. It classifies failures by where in the burst
they happen:

| What failed | Backend reaction | `BackendError` |
|---|---|---|
| Device NACK, other I/O error, or read-back mismatch | retry the burst 3 times with 10, 20, 40 ms back-off | `NoDevice` (NACK) or `Bus` |
| Multiplexer select or verify fails (NACK, wrong mask) | the same retries, then one multiplexer reset and one more attempt | `Mux` |
| Multiplexer write times out (bus stuck with nothing selected) | multiplexer reset at once, one more attempt | `Mux` |
| The very first select of the process times out (normal after the power came on, section 1.2) | one more attempt, without a reset and without `degraded`; if that times out too, as above | `Mux` |
| A transfer **times out after the slot was selected** (including the read-back and the deselect) | no retry: multiplexer reset (RESET low 100 ms, high 100 ms), then verify that the bus works with no channel selected | `BusJam` if the bus is free again, else `Mux` |

A timeout is `ETIMEDOUT`, `EBUSY` or `EAGAIN` from the kernel. The backend
takes all three to mean that SDA or SCL is held low. That is right for
`EBUSY`; `ETIMEDOUT` can also mean that the kernel's I2C driver has crashed
(7.6). Distinguishing a jam from a
NACK is the key step: a NACK is retried, a jam is not, because every retry
would stall all reactors for a kernel timeout.

The core reacts by class:

| `BackendError` | Scope | Core reaction | `HalError` to the caller |
|---|---|---|---|
| `NoDevice` | slot | from a probe: the slot is empty; otherwise a failure | `Bus` |
| `Bus`, `Timeout` | slot | failure counter + 1; at `fault_after_failures` (5) the reactor becomes `Faulted` | `Bus` |
| `BusJam` | slot | the slot is quarantined and its reactor `Faulted` at once (7.5) | `Bus` |
| `Mux` | bus | bus marked unusable; a bus fault after `bus_fault_after` (7.6). Not counted against the reactor | `Bus` |
| `InvalidArgument`, `Unsupported` | call | a core bug | `Internal` |

Any successful operation on a reactor resets its failure counter.

**Unconfirmed switch-offs count on their own.** A failed write of HEAT, UV
or a pump to its safe value (0, off) leaves the off pending (its safe
value is rewritten by every safety pass) and counts against that output:
a count per output, reset only by a successful write of that output (or
when the reactor's output bookkeeping is dropped: a fault, an
initialisation, a power cut). The reactor's count for
`fault_after_failures` is the higher of its failure counter and its
longest such count, so an off that keeps failing faults the reactor (all-off,
else the controlled power cycle of 7.8) after 5 attempts, even while other
operations on it succeed. Jams and multiplexer errors have their own paths
and don't count. `ReactorInfo::consecutive_failures` reports that higher
count.

### 7.2 Reactor state machine

`ReactorState` has three values. A device the HAL has never seen is not
known at all: `devices()` does not list it and operations fail with
`Absent`.

```mermaid
stateDiagram-v2
    [*] --> Absent: first found by a scan
    Absent --> Ready: scan finds a unique ID and init succeeds
    Ready --> Absent: scan finds the slot empty or the ID unreadable
    Ready --> Faulted: fault
    Faulted --> Ready: scan or reset_fault or reprobe_slot and init succeeds
    Faulted --> Absent: scan finds the slot empty
    Absent --> Faulted: init fails or duplicate ID
```

| State | Meaning | Operations |
|---|---|---|
| `ready` | present, initialised, usable | all |
| `absent` | known, but not found in any slot by the latest scan | `info`, `wait_events`; everything else fails with `Absent` |
| `faulted {reason}` | present but unusable | `info`, `wait_events`; everything else fails with `Faulted` |

`FaultReason`:

| Reason | Cause |
|---|---|
| `operation_failures {consecutive, last_error}` | `fault_after_failures` (5) operations failed in a row |
| `internal_thermometer {detail}` | in `read_temperatures`, the internal thermometer failed while the IR thermometer answered |
| `init_failed {detail}` | chip initialisation failed |
| `bus_jam {detail}` | selecting the reactor's slot jams the bus (7.5) |
| `duplicate_id {slots}` | the same device ID was read in two or more slots |

**Entering `Faulted`:** the device's leases are dropped, its output
bookkeeping is reset, running tagged actions complete with `fault`, and the
executor makes one best-effort all-off. The all-off is skipped for a bus
jam, which must not select the slot again (7.5). If hazardous outputs were
on and the all-off fails, section 7.8 applies.

**Leaving `Faulted`:** only through a scan (the supervisor requests one
every 60 s), `reset_fault` or `reprobe_slot`. They probe the slot, read the
ID and re-initialise the chips; `boot_epoch` increases.

Each slot has a content as well, reported in `HalHealth` (and by `reprobe_slot`):

| `SlotContent` | Meaning |
|---|---|
| `empty` | the internal thermometer did not answer |
| `device {device_id}` | a reactor with a readable, unique ID |
| `unidentified {detail}` | the internal thermometer answers but the ID cannot be read. The slot has no device ID, so nothing above the HAL can address it |
| `duplicate {device_id}` | this slot reported an ID that another slot also reported |
| `jammed {device_id, retry_in_s}` | quarantined; re-probed after `retry_in_s` seconds, then with the back-off of 7.5 |

### 7.3 Scan

A scan finds out what is plugged in where.

1. **Probe** every slot in parallel on the executors: read the internal
   thermometer (three immediate attempts, as in legacy); if it answers,
   read the device ID. Quarantined slots are skipped unless their back-off
   has elapsed.
2. **Confirm silence.** A Ready reactor that did not answer is probed up to
   two more times, 300 ms apart, before it is declared gone, unless its ID
   was found in another slot. The periodic scan probes every running
   reactor once a minute; without this, one bad millisecond would pause a
   running experiment. `reprobe_slot` trusts the first probe.
   Likewise, an ID that differs from that of the device in the slot is read
   up to two more times before the HAL takes it for another device.
   During the confirmation the reactor stays Ready with its bookkeeping,
   so TTLs, leases, the interlock and safety passes keep running; the
   confirmation sleeps on `hal-maint`, which can delay a power cycle and
   bus recovery by up to about 0.6 s plus two probes.
3. **Update the routing table.** Duplicated IDs fault the device and mark
   every slot involved. A device that is no longer found becomes `Absent`
   (its leases are kept until they expire). A probe that fails without a
   clear answer leaves the slot unchanged and counts as a failure of the
   device there.
4. **Initialise** every device that is new, moved to another slot, or not
   Ready (7.4). A Ready device in the same slot is left alone.

Concurrent `scan` calls are coalesced into one scan. Moving a reactor to
another slot, even during a run, is not an error: the next scan routes to
the new slot and re-initialises the chips; unexpired leases survive.

### 7.4 Initialisation, `boot_epoch` and power loss

A reactor's chips are initialised whenever the reactor goes from not Ready
to Ready, shows up in a different slot, or is found to have lost power.
Initialisation (`SlotBackend::init`, 1–2 s):

1. DAC to 0; both PCA9685 chips set up with the legacy prescales and all
   channels 0;
2. LED board detection as in the legacy `initialise`: an `nm583` shot (gain
   10, 10 steps) as baseline, then with LEDH at 0.1, and the same for LEDG.
   An LED "responds" if the lit reading exceeds 3 × baseline + 20. Only
   LEDH responding means board V2, only LEDG means V1; anything else is
   taken as V1 with a warning, as in legacy.

Every initialisation leaves all outputs off and increases `boot_epoch`.
The core forgets the device's output bookkeeping (everything is 0 now);
leases survive. Clients see the new `boot_epoch` in `LeaseGrant` and
`ReactorInfo` and re-apply their desired outputs. This one rule makes
recovery automatic and idempotent for every cause: HAL start, recovery from
a fault, a moved reactor, a power loss.

**Power-loss detection.** Every `renew` reads PCA9685 MODE1 and the
prescale of the reactor chip and MODE1 of the pump board. If any is back at
its power-on value, the reactor lost power since its initialisation: it is
re-initialised before `renew` returns, and the returned `boot_epoch` shows
it. In legacy a reactor that lost power silently came back with the wrong
PWM frequency. The lease is extended before the check; if the check fails
with a bus error, the lease stays extended and the call returns `Bus`.

### 7.5 Jammed slot

A reactor that has lost its own power, or a wet or half-plugged connector,
holds SDA or SCL low as soon as its channel is selected. Every transfer then
times out, for every reactor, until the multiplexer is reset. (That an
unpowered reactor alone does this is inferred. When the watchdog cuts the
power, the bus is dead for a different reason: section 1.2.)

**Quarantine.** When the backend reports `BusJam` for a slot, the reactor
there becomes `Faulted (bus jam)` at once and the slot is quarantined: it
is never selected again except by

* the backed-off re-probe: after 30 s, then 60 s, then every 300 s; one
  select and one thermometer read, followed at once by a multiplexer reset
  if it jams again;
* an explicit `reprobe_slot` or `reset_fault`;
* the single emergency-off burst below.

A successful re-probe runs the scan steps for that slot: the reactor is
re-initialised and Ready again. The other slots are unaffected throughout.
A job that sees `BusJam` or `Mux` makes no further call on its slot.

**Jammed with the heater or UV on.** The jammed reactor's PWM chip keeps
driving whatever it was driving. A heater left on there runs with no IR
reads, no TTL and no interlock, and can burn out the element. So when a
slot jams while its HEAT or UV may be on (desired level above 0, or an off
write pending):

1. **Emergency off, once, at once.** The executor calls
   `SlotBackend::emergency_off`: one select–write–deselect burst that sets
   the HEAT, UV and all-LED registers of the reactor PWM chip to 0, a
   single attempt with no read-back and no retries. The executor does no
   bus recovery itself: if the bus stays blocked, the maintenance thread
   recovers it (below, including a driver reload), while the watchdog keeps
   toggling. If the writes were acknowledged, the slot is quarantined as
   usual.
2. **Controlled power cycle** if the emergency off failed. Once the slot's
   deadline has passed (the earliest remaining TTL or pump run of its
   hazardous outputs, 7.8; immediately if one already has run out or the
   state is unknown), the HAL stops toggling the watchdog for
   `powercycle_off_s` (3 s; the reactors drop out about 1.5–1.9 s after the
   last toggle, measured on the device). All reactors lose power. The HAL
   then resumes toggling, waits `boot_wait` and rescans with forced
   re-initialisation of every reactor. `HalHealth::healthy` is false
   meanwhile and `watchdog.stopped_reason` says why.
3. **No rate limit, no manual-only state.** The re-initialisation scan
   after the power cycle probes the quarantined slots too (like every
   re-initialisation after a watchdog stop, 7.7); a slot that still jams
   goes back into quarantine with the normal back-off (30 s, 60 s, 300 s,
   repeated). No slot is ever quarantined for good: a reactor that comes
   back is re-admitted by itself. This is safe: after a power cycle its heater is off, and the slot is only ever
   selected again by a probe whose success re-initialises it with all
   outputs off. The controlled power cycle itself needs no rate limit, as
   it only happens while the output may be on and the TTL has run out.

**A jam while the HAL's own watchdog has cut the power is not a slot
fault.** The multiplexer loses its power together with the reactors and the
whole bus is dead (section 1.2), so a job that was still running when the
watchdog stopped (or a call that arrives within the drop-out time after the
last toggle) can report `BusJam` for any reactor. If
the core is paused, the watchdog is stopped, a controlled power cycle is
running, or the last watchdog toggle is more than 1.5 s ago (the measured
drop-out time), the jam is only logged: no quarantine, no fault, no
emergency off. If the pause has not begun yet, it begins (7.7), and the
normal re-initialisation follows. A write that fails while the core is
paused is not queued again (the pause dropped the bookkeeping).

The trade-off is deliberate: a brief pause of all reactors (3 s off, 2 s
boot wait, re-initialisation; every experiment continues after re-applying
its outputs) is preferred to one uncontrolled heater. A running pump makes
a jammed slot hazardous too, because the emergency off does not write to
the pump board (7.8). If the watchdog is disabled in the configuration, no
power cycle is possible: the HAL logs an error and the slot stays
quarantined with the normal back-off.

### 7.6 Global bus fault

Some faults are global: the multiplexer cannot be switched, or the bus
stays jammed with no channel selected even after a reset. Causes:

| Cause | Error | What ends it |
|---|---|---|
| The power is cut (watchdog not toggled) | `EBUSY`, at first `ETIMEDOUT` | toggling again |
| The kernel's I2C driver has crashed | `ETIMEDOUT` while powered, `EBUSY` while not | reloading the driver |
| A fault on the BeagleBone's side of the multiplexer | either | a repair |
| A jammed slot on a control board without the RESET line (V1.1) | either | freeing the slot |

The HAL neither detects the control board's revision nor is configured
with it: on a V1.1 board the reset pulse does nothing, and a jammed slot
ends in this global fault.

* While the bus is unusable, the maintenance thread calls
  `Backend::recover_bus` (reset pulse and verification) at most once per
  second.
* After five failed recoveries in a row (and every five more) the
  maintenance thread's recovery also **reloads the kernel's I2C driver**:
  1. it starts to unbind the driver from the controller in sysfs, on a
     thread of its own, because this lasts until no program has the bus open
     any more;
  2. it closes the bus, and kills (SIGKILL) every other process that has it
     open, again every 100 ms until the unbind is done. Unbinding first
     means that (almost) nobody can open the bus anew meanwhile;
  3. it binds the driver again and reopens the bus.

  There is no time limit. Other operations fail at once meanwhile, so the
  HAL keeps answering, and the watchdog works as usual.
* `BusHealth::unusable_for` says how long the bus has been unusable, whatever
  is being done about it, until it works again. It is measured with the
  monotonic clock. The HAL has no notion of a bus that is beyond recovery.
* If the bus stays unusable for longer than `bus_fault_after` (10 s), there
  is a bus fault. The HAL then **cycles the power until the bus works
  again**, as legacy does by exiting and being restarted: the watchdog stops
  for `powercycle_off_s` (3 s) and every reactor loses power; it resumes,
  and after `boot_wait` recovery is tried again (without power it cannot
  succeed); if the bus is still unusable after another `bus_fault_after`,
  the power is cut again. Device operations stay paused (7.7) throughout,
  `BusHealth::state` is `fault` and the HAL is unhealthy.
* `BusHealth::state` is `degraded` while the bus is unusable for less than
  that, and for 60 s after any multiplexer error, reset or jam (real
  backend).

A per-reactor `Faulted` state never affects the watchdog.

### 7.7 Pause while unpowered

Whenever the watchdog stops toggling (bus fault, stuck executor, controlled
power cycle), the reactors and the multiplexer lose power, and the whole bus
is dead (section 1.2). So the core **pauses** device traffic:

* device operations and scans fail with `Unavailable`; safety passes and
  re-probes are skipped, and so is the recovery of the bus;
* the output bookkeeping of every device is reset (the chips are off after
  the power loss); leases are kept; running tagged actions complete with
  `fault`.

When the HAL is healthy again, the watchdog resumes, the maintenance thread
waits `boot_wait` (and until the bus works, after a bus fault) and runs a scan with forced re-initialisation of every
reactor (`boot_epoch` + 1 everywhere); quarantined slots are probed by that
scan whatever their back-off says (every reactor was off, so a jam they
reported before says nothing now). The pause ends after that scan. If the
watchdog stops again before the boot wait is over, the scan is put off.

**A gap between watchdog toggles of more than 1.5 s** (the process was
stopped with SIGSTOP, or the watchdog thread was starved) is handled like a
stop: the reactors lost power in the gap, so the core pauses and
re-initialises after `boot_wait`, as above. The same holds when a jam
reports it first (7.5).

**The real backend refuses every transfer** if the watchdog was not toggled
for 1.5 s, and until 1.5 s after it was toggled again. This
covers operations that were already running when the pause began, or when
the process was stopped: they end with `BusJam`, which does not count
against the slot then.

**The power was off long enough.** If the watchdog has been stopped for at
least `powercycle_off_s` (stop, gap or controlled power cycle), that was a
power cycle: the unconfirmed-off slots and the quarantined slots that may
be hot are cleared, and a scheduled controlled power cycle does not follow
(it would only extend the off time). Nothing is recorded.

### 7.8 Dropped output bookkeeping needs a confirmed off

The core forgets a device's outputs on several paths: a scan no longer
finds the reactor, a fault, a failed initialisation, a duplicate ID, a
pause, an all-off. Forgetting them also ends the TTL, the lease and the
interlock reads for them. But a probe can miss a powered reactor (three
NACKs, or a dead ID chip) whose PWM chip still drives the heater.

The invariant: **bookkeeping of a hazardous output (HEAT, UV or a pump) is
only dropped together with a confirmed off.** A confirmed off is

* a successful initialisation or all-off of the slot, or
* the power loss of a controlled power cycle.

Otherwise the slot goes on a list of *unconfirmed* slots, each with its own
deadline: the time when its outputs would have gone off anyway. A slot that
is still on the list at its deadline causes a controlled power cycle (7.5),
which empties the list. The deadlines:

| Dropped output | Time until the deadline |
|---|---|
| HEAT or UV with a TTL | the remaining TTL, at most the TTL cap |
| UV pulse | the remaining pulse, at most `max_uv_ttl` |
| Pump | the remaining run, at most `max_pump_run` |
| An off write that was still pending | none |
| Any of these at a watchdog pause | at least `boot_wait` + 10 s, so that the re-initialisation can confirm first |

A slot with several dropped hazardous outputs has the **earliest** of
their deadlines: the power cycle cuts them all at once, and waiting for the
latest would let, say, a pump whose run is over keep pumping until the
heater's TTL runs out. A slot put on the list again keeps the earlier of
its old and new deadlines.

A successful initialisation or all-off of the slot takes it off the list.
So that a reactor that only lost its connection for a while does not cost
the others their power, the safety thread makes **one last all-off** on the
slot 1 s before its deadline (not on a jammed slot, 7.5, nor while paused,
7.7). It does not delay the power cycle. Consequences:

* a running pump makes a jammed slot hazardous even if the emergency off
  succeeds;
* a re-probe that finds a hot jammed slot empty or unidentified keeps the
  deadline; only a successful initialisation or all-off clears it;
* a write that completes while the core is pausing is not recorded but may
  have switched something on: the slot is treated as unconfirmed;
* an all-off requested while paused fails with `Unavailable` instead of
  reporting success for writes it could not make.

In the code, `Device::reset_outputs` and `Device::fault` return a
`#[must_use]` value (`Dropped`): every call site confirms an off,
escalates, or states which path is responsible.

### 7.9 What can leave an output on, and what bounds it

| Situation | What may stay on | Bound |
|---|---|---|
| Client dies or hangs (stops renewing) | heater, UV | the TTL: ≤ 120 s; 30 s with the reactor process |
| | pump | its current run, ≤ 300 s |
| | pulse | its end or the lease expiry, whichever is sooner |
| | LEDs, laser, stirrer | lease expiry: ≤ 120 s; 30 s with the reactor process |
| Client alive but heating too much | heater | interlock: 3 good reads above the cut-off, 4–6 s; the setpoint cap above the HAL |
| IR sensor dead, missing or glitching | heater at the duty the script chooses | nothing in the HAL (deliberate, 5.2); the thermostat script decays its duty to 0 |
| IR sensor plausible but wrong | heater up to full duty | nothing; the same as in legacy |
| Off write fails (bus errors on one reactor) | that output | retried every 250 ms; 5 failures of that off (counted on their own, 7.1) fault the reactor, which tries an all-off; if that fails, a power cycle at once (7.8). A heater keeps its IR reads and interlock until the off is confirmed (5.1) |
| Slot jams with heater or UV on | heater, UV | emergency off at once; else power cycle when the TTL runs out |
| Slot jams with a pump running | pump | power cycle when the run would have ended, unless a re-probe and initialisation succeed first |
| Scan loses a powered reactor | anything | all-off attempt; else power cycle after the remaining TTL or run (7.8) |
| An executor hangs in a bus call | everything on that slot | no progress for 5 s: watchdog stops, power lost about 2 s later |
| Bus unusable | everything | 10 s: watchdog stops for 3 s, again and again (7.6) |
| HAL process dies, is killed, or a HAL thread panics | everything | the watchdog stops with the process: power lost about 2 s later; the respawned HAL power-cycles at its start (8) |
| `hal-safety` stops running (blocked, starved) | everything | its heartbeat: the HAL aborts after 1.25 s (8), as above |
| HAL shut down cleanly | nothing | all-off, then the watchdog stops |
| The transistor of the heater or the UV LED has failed short | heater, UV | **none**: a power loss does not cut their 12 V (1.2). Unplug the reactor's 12 V supply |
| Watchdog disabled by configuration | a jammed reactor's heater | **none** beyond the emergency off: no power cycle is possible |

---

## 8. Watchdog

The control board has a hardware watchdog on P8_11 (the circuit: section
1.2). **The reactors are powered only while that pin toggles.** Without
toggling, after about 1.5–1.9 s every reactor loses its 3.3 V and 6 V, and
the multiplexer and the I2C pull-ups lose their power too, so the whole bus
is dead. The 12 V of the heaters and UV LEDs stay connected; they go off
because their transistors are no longer driven. The HAL uses this both ways:
as the dead-man's switch it was built as, and as its last resort for
switching everything off.

* **Timing** (legacy, `[watchdog]`): high 50 ms, low 150 ms, on the thread
  `hal-watchdog`.
* **Start-up: a power cycle.** The watchdog thread starts first and holds
  the pin low for `safety.powercycle_off_s` (3 s, longer than the
  drop-out), so every reactor loses power whatever a previous HAL process
  left on: a HAL respawned after a crash a second ago, or a slot whose
  reactor probes unidentified and so is never initialised. Then it
  toggles, and the core waits `boot_wait` (2 s, legacy) before any bus
  traffic. A HAL start therefore cuts every reactor's power for about
  5 s.
* **`hal-safety`'s heartbeat.** The safety thread counts a beat each
  round of its loop (at least every `safety_tick`). The watchdog thread
  checks it every toggle: if it hasn't moved for 1 s plus `safety_tick`
  (1.25 s by default; counted in the watchdog thread's own rounds, so a
  stop of the whole process doesn't count), the HAL aborts as on a panic
  in a HAL thread (section 1.4: a non-blocking log line, then abort). No
  TTL, lease or pump stop is enforced without `hal-safety`; the
  supervisor respawns the HAL at once, and the new HAL power-cycles at its
  start. (Only stopping the toggling would leave the reactors unpowered
  until the supervisor's health polls fail, or for ever while `health`
  still answers.)
* **Gate.** The pin toggles only while the HAL is healthy
  (`HalHealth::healthy`), except that during a bus fault it also toggles for
  the attempts to recover the bus (7.6):

| Condition | Unhealthy when |
|---|---|
| Executors | a job is running on some executor and no backend call of it has returned for `executor_stuck_after` (5 s) |
| Bus | unusable for longer than `bus_fault_after` (10 s) |
| Controlled power cycle | one is in progress (7.5) |

* **Stuck means no progress, not a long job.** Every backend call that
  returns counts as a heartbeat of its executor, except calls that end in a
  jam, multiplexer error or timeout (those are the symptoms the check looks
  for). A job with many slow calls is healthy; one hung call is stuck. The
  hazard of a hung call is real: it blocks the safe-off writes of that
  slot, so its TTLs and pump stops cannot be enforced. A jam costs one
  failed call plus the emergency-off burst (about 3 s without a beat),
  below the limit. The length of a whole job is not bounded: that slot's
  safety passes wait for it (a spectrum: at most 255 steps of about
  0.9 s).
* **Stopping** powers down every reactor and pauses bus traffic (7.7).
  After the HAL is healthy again, everything is re-initialised.
* **Legacy comparison.** Legacy toggled the pin from a thread with no
  condition at all: it only proved that the process was alive. A
  per-reactor fault never stops the watchdog here.
* **Disabled watchdog** (`enabled = false`): the pin is not driven and no
  boot wait is made. This is for backends without the power dependency. On
  the real hardware the reactors would be unpowered and the bus dead.
* **Simulator.** It records the pin calls and by default keeps the reactors
  powered. `SimBuilder::watchdog_powers_reactors(trip)` (binary:
  `--sim-watchdog-powers-reactors`, trip 1.7 s) models the power
  dependency.

---

## 9. Threads, executor and locking

### 9.1 Threads

| Thread | Job |
|---|---|
| `hal-exec-M0`…`M7` | one per slot; owns that slot's `SlotBackend` and runs its jobs. The only threads that touch reactors |
| `hal-safety` | fires pump ends, pulse ends and spin-up steps at their deadlines, and answers `wait_events` long polls whose `max_wait` ran out; every `safety_tick` (250 ms): lease expiry, TTL expiry, interlock reads due, and the same deadlines again as backstop. Changes the desired state and queues safety passes. Never touches the bus |
| `hal-maint` | requested scans (joined), `reset_fault`, `reprobe_slot` and fault injection as they come; every 250 ms: bus recovery (at most once per second), the controlled power cycle, re-initialisation after the watchdog resumed, re-probes of quarantined slots, optional auto-scan |
| `hal-watchdog` | evaluates the gate and toggles the pin |
| `cq-dispatch` | the dispatcher of `hal.sock`: reads requests, answers the `Inline` ones (`info`, `acquire`, `devices`, `health`, …) from memory, and starts the others in their completion form; never waits for a reactor |
| `cq-dispatch-ext` | the same for `hal.ext.sock` (the manager's forwarding, `chibio-hal-client`), at the HAL's priority like `cq-dispatch`: its handlers take the locks the real-time threads take, so at normal priority a preempted holder could make `hal-watchdog` or `hal-safety` wait |
| pipe watcher | shuts the HAL down as on SIGTERM when the supervisor's pipe closes (the supervisor died) |
| main | waits for a signal |

**Scheduling.** The HAL runs real time (`SCHED_FIFO`, priority 40, above the
supervisor's 35 and the reactors' 30): `hal-safety`, `hal-watchdog`, the
executors, `hal-maint`, `cq-dispatch`, `cq-dispatch-ext` and, at
shutdown, the main thread.
All of them sit at the one priority; the other threads run at normal
priority. Early in `main` the process sets `RLIMIT_RTTIME` (soft = hard =
1 s, no `SIGXCPU` handler): a real-time thread that runs 1 s without
blocking kills the process. Such a spin is a bug in our code, and the
crash is the tested recovery (a HAL crash, handled like any other). `CHIBIO_RT=off` turns all this off; without the permission the
process runs at normal priority. The allocator is mimalloc, because the
libc of the device build spins on a lock that a real-time thread can
never get while a lower thread holds it (design.md). `hal-safety`
and `hal-watchdog` allocate nothing while nothing is due.

All core threads wait only through the `Clock` abstraction and register
with it, so the whole core runs deterministically on a virtual clock in
tests ([design.md](design.md), "Time").

### 9.2 Executor

Each slot has one executor: a thread with a job queue.

* **Serial per slot.** Jobs run one at a time in queue order, so operations
  on a reactor are atomic with respect to each other. Slots run in
  parallel; the bus lock interleaves them burst by burst.
* **Front of the queue.** The HAL's own safety work (safety passes,
  all-off) is queued at the front; everything else at the back, in order,
  including a client's switch-offs (`set_outputs` with all levels 0,
  `run_pump` with duration 0, `stop_pumps`). A switch-off at the front
  could overtake an older switch-on of the same client still in the queue
  (with sequence number 0, as the manager forwards, nothing would then
  refuse the switch-on), and the output would stay on. A switch-off is
  never dropped, so it waits at most for the jobs before it.
* **Bounded queues.** A request with a deadline (`read`, `mutate`) that is
  not a switch-off is refused `Unavailable` without running when its
  slot's queue already holds `MAX_EXEC_QUEUE` (64) jobs. Switch-offs,
  `safety` and `always` requests and the HAL's own jobs are always queued.
  Likewise `hal-maint` takes at most `MAX_MAINT_QUEUE` (64) admin jobs
  (and callers joined to one queued scan), and a device at most
  `MAX_EVENT_WAITERS` (16) waiting `wait_events` polls; past them a request
  is refused `Unavailable`. A refused request did nothing; its client
  retries.
* **Safety pass.** A job that reads the IR temperature if the interlock is
  due and then writes the desired value of every resource marked *dirty*.
  At most one is queued per device.
* **Urgent work inside a long job.** A multi-shot spectrum job runs the
  waiting safety passes between its shots. Other front jobs (all-off) wait
  for the running job.
* **Routing.** A device operation looks up the device's slot, submits the
  job, and the job re-checks that the device is still Ready and still in
  that slot when it starts. If the device moved meanwhile, the call is
  routed again (up to three times).
* **Deadline.** A job whose request deadline passed while it was queued
  does not run (section 2.9).
* **Pause.** While bus traffic is paused (7.7), a device job returns
  `Unavailable` without touching the backend.
* **Replies.** A job answers through its completion (a callback). A job
  that is dropped (executor stopped) answers `Unavailable`. An operation
  that needs several jobs (`all_off_everywhere`) answers when the last of
  them is done (a join counter).

### 9.3 Desired state and the safe value

The state holds the *desired* level of every output and pump. Hardware
writes happen only on the slot's executor.

* A safety transition (lease expiry or release, TTL expiry, pump or pulse
  end, interlock trip, spin-up step) changes the desired state at once,
  under the state lock, and marks the resource dirty. A safety pass at the
  front of the queue then writes it.
* An ordinary job (`set_outputs`, `run_pump`, `pulse`) validates under the
  lock, writes without the lock, and then records the new desired state
  under the lock, but only if the device is still Ready, not paused, the
  lease still live and (for the heater) the interlock not locked. Otherwise
  it records nothing, marks the resources dirty and requests a safety pass.

So when a safety transition races with a write, **the safe value wins**:
the pass queued by the transition runs after the in-flight write and writes
0.

### 9.4 Locks

| Lock | Protects | Held across |
|---|---|---|
| State (`Inner::state`) | devices, slots, leases, desired outputs, running scan, pause and power-cycle flags | short sections only. Never a backend call, a clock wait or a wait for a reply |
| Watchdog status | `WatchdogStatus` | reading executor status in `health` |
| Executor queue (one per slot) | queue, current job, stopped flag | the heartbeat lock only |
| Event hub waiters | the signals of `wait_events` callers | raising them |
| Bus (`Bus::inner` and its condition variable) | the I2C file descriptor, "reset in progress" | one whole burst, including kernel I2C timeouts. Never a sleep |
| Bus reset pin | the RESET GPIO | the 100 ms reset pulse |
| Bus statistics; watchdog pin | counters; the watchdog GPIO | nothing |

Lock order in the core: **state → watchdog status → executor queue**, and
state → event hub. Nothing that holds an executor queue lock takes another
core lock. The bus locks are never held together with a core lock and are
not nested with each other. There is no cycle, so the core cannot deadlock
on its own locks.

Two rules are enforced by code. Sleeping while holding the bus lock panics
(`gpio::sleep` checks a per-thread flag set by `Bus`). And during a
multiplexer reset the bus is marked as recovering: other bursts wait on the
condition variable, while the bus mutex itself is released for the pulse's
sleeps.

### 9.5 Invariants

1. Only executor threads call a `SlotBackend`. The safety thread never
   touches the bus.
2. The state lock is never held across a backend call or a wait.
3. The bus lock covers one burst and is never held across a sleep. While
   one reactor's spectrometer integrates, the bus is free for the others.
4. The safe value wins every race with a write (9.3).
5. Nothing is clamped: an argument is applied as given or rejected.
6. A mutating operation never starts after its request deadline; a safety
   operation is never dropped for one (2.9).
7. After a job sees `BusJam` or `Mux` it makes no further call on that
   slot.
8. A quarantined slot is selected only by a re-probe (backed-off or
   explicit) and by the single emergency-off burst.
9. Bookkeeping of a hazardous output is dropped only with a confirmed off
   or an escalation (7.8). "May be hot" is cleared only by a confirmed off
   or a completed power cycle, never by a mere change of the slot's
   content.
10. The watchdog thread cannot be blocked by the bus: its gate takes only
    core locks and reads counters. A thread that held the state lock for
    ever would also stop the toggling, which is the safe direction.
11. A reactor fault never stops the watchdog or ends the process.

---

## 10. Backends and drivers

### 10.1 The backend traits

`chibio_api::backend` defines what the core needs from the hardware. The
core validates every argument before calling a backend.

`Backend` (shared, callable from any thread):

| Method | Purpose |
|---|---|
| `kind()` | `real` or `sim`, for `HalInfo` |
| `slots()` | the slots served (the real backend: all 8) |
| `open_slot(slot)` | the per-slot handle; called once per slot at start-up, no bus traffic |
| `set_watchdog_pin(high)` | drives the watchdog pin; the core's watchdog thread does the timing |
| `bus_health()` | counters and bus state, no I/O |
| `recover_bus()` | multiplexer reset and verification that the bus is free; after repeated failures also a reload of the I2C driver (7.6) |
| `sim_set_od(slot, od)`, `sim_snapshot(slot)`, `fault_inject(spec)`, `fault_clear(id)`, `fault_list()` | simulator only; `Unsupported` otherwise |

`SlotBackend` (owned and called by exactly one executor thread):

| Method | Purpose | Typical duration |
|---|---|---|
| `probe()` | is a reactor plugged in? (internal thermometer) | 5 ms |
| `read_device_id()` | the ID words of the IR thermometer | 10 ms |
| `init()` | chip set-up, everything off, LED board detection | 1–2 s |
| `power_lost()` | PWM chips back at power-on defaults? | 5 ms |
| `set_output(output, level)` | one output's raw level | 5 ms |
| `set_pump(pump, drive)` | one pump's H-bridge: off, forward, reverse | 5 ms |
| `read_temperature(sensor)` | one thermometer, decoded, unfiltered | 2–5 ms |
| `read_spectrum(shot)` | one shot of up to 6 bands, with the retry | 0.2–0.9 s per attempt |
| `emergency_off()` | the single-burst off for a jammed slot (7.5); default `Unsupported`, which escalates | 5 ms |
| `all_off()` | everything off, best effort on every chip | 20 ms |

Division of work:

| Concern | Backend | Core |
|---|---|---|
| Multiplexer select, verify, deselect; bus lock per burst | ✔ | |
| Retrying a failed burst; multiplexer reset; jam detection | ✔ | |
| Register sequences, decoding, legacy constants; PWM read-back | ✔ | |
| LED board detection; spectrometer timing and per-shot retry | ✔ | |
| Range checks, leases, TTLs, spin-up timing, illumination restore | | ✔ |
| IR glitch filter, thermal interlock | | ✔ |
| Failure counting, fault states, scans, `boot_epoch` | | ✔ |
| Watchdog timing and gating (the backend only drives the pin) | | ✔ |

### 10.2 The real backend

`RealBackend` and `RealSlot` in `chibio-hal` consist of three layers:

* **`i2c`**: the SMBus primitives the legacy libraries used (`read_byte`,
  `write_byte_data`, `read_byte_data`, `read_word_data`) on `/dev/i2c-2`,
  and the classification of errno values into NACK, timeout and other;
  keeping the controller awake (1.4) and reloading the driver (7.6).
* **`bus`**: the multiplexed bus. `Bus::burst(slot, retry, f)` runs `f` as
  one select–verify–transfer–deselect burst with the retries, jam detection
  and multiplexer reset of section 7.1. Retry policies: *standard* (3
  retries with back-off), *probe* (3 immediate attempts; a NACK is not an
  error, an empty slot is normal), *once* (the emergency off).
* **`drivers`**: one module per chip (table in section 1.2) plus `leds`
  (board detection). A driver may group several register accesses of one
  operation into one burst. Legacy made one burst per register access; the
  register sequence at the device is the same, only the number of
  select/deselect pairs differs.

`all_off` follows the legacy `turnEverythingOff`: DAC 0, all-call 0 on the
reactor chip (read back), all-call 0 on the pump board (repeated), then
stirrer, heater and UV 0 individually. Every step is attempted even if one
fails, except after a jam or multiplexer error.

### 10.3 `FakeBus`

`chibio_hal::fake::FakeBus` is an in-memory I2C bus with the multiplexer
and register-level models of the chips of up to eight reactors. It
implements the raw `I2cBus` trait, so the real `Bus` and the real drivers
run on top of it on the host. It records every transfer and can inject
faults: NACKs, timeouts and wrong read values on matching transfers, a slot
that jams the bus until the multiplexer is reset, and a global jam. Its
chip models follow the fakes of the legacy test harness
(branch `legacy_harness`), so the same set-up gives the same register values
and counts as legacy.

### 10.4 The simulator

`chibio-sim` provides `SimBackend`, a `Backend` whose slots hold simulated
reactors. It is used in-process by tests (with a virtual clock) and served
by `chibio-hal --backend sim` for full-stack runs without hardware.

Physics, evaluated lazily on the clock, per reactor:

* logistic growth with a temperature-dependent rate;
* dilution from pump run time (inflow adds sterile medium, outflow removes
  culture down to the waste tube's end at 20 ml); the vial holds 25 ml,
  anything above overflows, which is logged and counted (`overflow_ml`);
* OD to laser transmission through the legacy calibration formula, so a
  controller using the legacy formulas recovers the true OD, with seeded
  noise;
* LEDs into the spectrometer bands (board V1 or V2) and fluorescence from
  blue and UV excitation;
* a first-order thermal model (ambient 25 °C, heater input, time constant
  of minutes) with the three thermometers, each with its own lag and noise.

Fault injection:

| Target | Faults |
|---|---|
| Topology | plug, unplug, move a reactor to another slot, set a duplicate device ID, make the ID unreadable |
| Slot | fail operations (NACK, bus error, timeout; optionally one kind of operation), carry a write out but report a failure, jam the bus, slow operations down, hang operations |
| Bus | make the bus unusable |
| Reactor | power-cycle, cut power, thermometer faults (stuck, fixed value, garbage, failing, offset, noise), spectrometer faults (stuck, saturated, garbage, failing, scaled, dark), ambiguous LED detection |

Tests install faults through methods of `SimBackend`, or, also in a running
simulated HAL, as a `FaultSpec` with a schedule (start, duration, bursts,
probability, number of hits; `HalAdmin::fault_inject`, `chibioctl fault`).

Tests read the ground truth through `snapshot`, `output_level`,
`pump_drive`, `op_count` and `watchdog_stats`. Everything is deterministic
for a seed. With "nominal latency" the operations take their real-hardware
durations on the clock.

`sim_set_od` (`chibioctl sim inoculate`) sets the true density of a
simulated vial, so that a demo or test can follow the real workflow of
calibrating on a blank vial and then inoculating. `sim_snapshot` (`chibioctl
sim snapshot`) reports the ground truth of a running simulated HAL.

### 10.5 The hardware lock

Only one program may drive the bus and the GPIOs at a time. Every program
that touches them holds an exclusive `flock` on `/tmp/chibio-hw.lock`:

* `chibio-hal --backend real` takes it without waiting at start-up, refuses
  to start if it is held, and keeps it for its whole lifetime;
* hardware tests run under `flock` ([DEVELOPMENT.md](DEVELOPMENT.md)).

Both programs also refuse to run while the legacy `app.py` is running,
since it would drive the same multiplexer. The simulator backend takes no
lock.

### 10.6 Tests against legacy

The drivers are checked against **golden traces** of the legacy code
(`tests/fixtures/golden/*.json`, produced by running `app.py` against fake
chips with the harness on the branch `legacy_harness`). The test `chibio-hal/tests/golden.rs`
replays the same cases through the real drivers on `FakeBus` and compares
the device-level transfers (address, register, value, in order) and the
decoded results. Multiplexer transfers and legacy retry sleeps are not
compared.

The core has its own suites on a mock backend and on the simulator (leases and
envelope, interlock, faults and scans, jam escalation, unconfirmed off,
completions, precise timing, concurrency).

### 10.7 Legacy fidelity and intended differences

Kept from legacy on purpose:

| What | Where |
|---|---|
| PWM register arithmetic, read-back on the reactor chip, repeated writes on the pump board | `pca9685` |
| PWM prescales `0x03` and `0x1e`; chip set-up sequence | `pca9685` |
| Laser scaling `sf = 0.303` and the DAC code formula | `dac` |
| Stirrer spin-up levels and hold times | `safety::stir_spinup`, core |
| Spectrometer SMUX map, register sequence and integration wait `(steps + 1) × 2.8 ms + 0.2 s`; one retry with a chip power-cycle | `as7341` |
| IR readings above 100 °C replaced by the previous good value | core (`read_temperatures`) |
| Device ID as unpadded decimal words | `mlx90614` |
| Presence probe: three immediate reads of the internal thermometer | `bus` (probe policy) |
| LED board detection (LEDH, then LEDG, at 0.1 on `nm583`; V1 if ambiguous) | `leds` |
| `turnEverythingOff` sequence | `RealSlot::all_off` |
| Pump H-bridge patterns, including the doubled off write | `RealSlot::set_pump` |
| Watchdog timing 50 ms / 150 ms and the 2 s boot wait | `safety::legacy` |
| Multiplexer reset pulse 100 ms low, 100 ms high | `bus` |

Intended differences:

| Legacy | Now | Reason |
|---|---|---|
| MCP9808 decode wrong for negative temperatures | correct 13-bit two's complement; identical for positive temperatures | a plain bug |
| `NIR` band never routed (SMUX byte `0x13` skipped), always read 0 | `0x13` is written; `NIR` reads light | a plain bug; legacy-style callers never ask for `NIR` |
| Failed spectrometer read returned fake "unity" values | the call fails with `Bus` | invented data must not reach a control loop |
| PCA9685 set up lazily on first use | set up in `init` | a reactor that lost power must not come back with the wrong PWM frequency |
| Spin-up re-run on every stirrer level change | only when starting from standstill | no reason to kick a running stirrer |
| 20 failed bus attempts: watchdog off, process exits | per-slot quarantine; global action only for global faults | section 7 |
| One multiplexer select per register access | one per operation | fewer transfers, same register sequence |
| Outputs stay on if their thread dies | leases and TTLs | section 3 |

---

## 11. Tools

How to run the server and the tools, with all options, is in
[DEVELOPMENT.md](DEVELOPMENT.md), "Running the HAL server". In brief:

### 11.1 `chibio-hal`

The server. `--backend real|sim` (default `real`), `--config <hal.toml>`
(without it: the defaults), `--socket-dir` (else
`$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`), `--log-level`. Simulator
options: `--sim-reactors M0,M2` (optionally `M0=<device-id>`),
`--sim-seed`, `--sim-initial-temp`, `--sim-initial-od`,
`--sim-doubling-time`, `--sim-nominal-latency`,
`--sim-watchdog-powers-reactors`. `--parent-pipe <fd>`: an end of file
on that fd (the supervisor died) shuts the HAL down as on SIGTERM. In
normal operation the supervisor starts it.

### 11.2 `chibioctl hal` and `chibioctl sim`

Diagnostics through the manager (`hal.json.sock`), which forwards them to
the HAL's external socket (`hal.ext.sock`). A device is given as a slot
name (`M0`) or a device ID (the HAL knows no readable names).

| Command | HAL operation |
|---|---|
| `chibioctl hal devices` | `devices` (table) |
| `chibioctl hal health` | the HAL's health as the supervisor publishes it (the `hal/` keys of the manager's `state`; the HAL's `health` is the supervisor's only) |
| `chibioctl hal hal-info` | `hal_info` (JSON) |
| `chibioctl hal scan` | `scan` |
| `chibioctl hal info <device>` | `info` |
| `chibioctl hal temps <device>` | `read_temperatures` |
| `chibioctl hal reprobe <slot>` | `reprobe_slot` |
| `chibioctl hal all-off <device>` | `all_off` |
| `chibioctl hal reset-fault <device>` | `reset_fault` |
| `chibioctl hal reset-heater-lock <device>` | `reset_heater_lock` |
| `chibioctl sim inoculate <device> <od>` | `sim_set_od` |
| `chibioctl sim snapshot <device>` | `sim_snapshot` |
| `chibioctl fault inject <target> <kind...> [schedule options]` or `fault inject --json-spec <json>` | `fault_inject` (prints the fault ID) |
| `chibioctl fault clear [id]` | `fault_clear` (no ID: all) |
| `chibioctl fault list` | `fault_list` |

The `fault` and `sim` commands work only against the simulator; the real
HAL refuses them (`InvalidArgument`; `fault` and `sim snapshot` show it as
"refused by the HAL"). Target:
`bus`, a slot (`M0`) or `device:<ID>`. Kinds: `fail [nack|bus|timeout]
[op]`, `jam`, `slow <delay>`, `hang [timeout]`, `applied-but-failed [op]`,
`bus-unusable`, `sensor <internal|external|ir> stuck|fixed V|garbage MIN
MAX|fail [failure]|offset D|noise SD`, `spectrum stuck N|saturated|garbage|
fail [failure]|scale F|dark`, `power-cycle`, `unpowered`, `unplugged`,
`id-unreadable`, `led-ambiguous`. Schedule options: `--start-after`,
`--duration`, `--burst ON/OFF`, `--probability`, `--count`. `chibioctl
fault inject --help` lists everything. `--json` prints the result as JSON.

The other `chibioctl` commands also go to the manager
([usermanual.md](usermanual.md), "chibioctl").

### 11.3 `chibio-hal-client`

A small test client of a running HAL, on its external socket
(`hal.ext.sock`): `devices`, `health`, `info-hal`, `scan`, `info`,
`temps`, `spectrum`, `set` (outputs under a lease, optionally with a TTL,
held for some seconds, then off and released), `pump`, `all-off`,
`all-off-everywhere`, `reprobe`, `reset-fault`, `stress` (one thread per
device for a given time; prints error counts and latency).

It enforces conservative test limits by itself, whatever the HAL would
allow: heater duty ≤ 0.3 and TTL ≤ 1 s; stirrer, LEDs and laser ≤ 0.5;
pumps ≤ 2 s; no UV. It has no temperature limit of its own: the HAL's
cut-off is the only one.
