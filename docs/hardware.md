# Chi.Bio hardware reference

This file describes the Chi.Bio electronics as far as they matter to this
software: the I2C bus, how each actuator is driven, and the stirrer in
detail. It complements [hal.md section 1.2](hal.md#12-hardware), which
already covers the addresses, the GPIOs, the power switching and the
behaviour observed on our device. Safety limits and the actuator envelope
are in [hal.md section 4](hal.md#4-safety-limits-and-actuator-envelope),
and the legacy picture is in
[legacy-architecture.md](legacy-architecture.md). This file does not repeat
them.

## Sources and confidence

No schematic is public. Everything here comes from the published
manufacturing files, **BOM13.zip**
(<https://chi.bio/wp-content/uploads/2021/05/BOM13.zip>; reactor "Side"
board V1.3, control board V1.2). These are the files used:

| File in BOM13.zip | Contents |
|---|---|
| `PCB Files/Assembly PCBs/<board>/BOM/Bill of Materials-<board>.xlsx` | per-board BOM with designators and Digi-Key part numbers |
| `PCB Files/Assembly PCBs/<board>/Pick Place/*.csv` | part positions (used to see which parts sit together) |
| `PCB Files/Assembly PCBs/Side/Job1.PDF` | Altium layer print of the Side board (silkscreen, copper); used to trace the stirrer stage |
| `PCB List.xlsx`, `Additional Materials.xlsx`, `Additional Notes.txt` | list of boards; off-board parts (fan, magnets, pumps, power supply) |

Digi-Key numbers were resolved to manufacturer parts on digikey.com
(December 2026). Each fact carries a mark, as in hal.md:

| Mark | Meaning |
|---|---|
| **[files]** | read from the manufacturing files or a datasheet; not measured on our device |
| **[traced]** | followed on the copper of `Side/Job1.PDF` by eye |
| **[device]** | observed on our device |
| **[inferred]** | concluded from the above, not confirmed |
| **[unverified]** | typical for this kind of part; no source for this exact part |

## 1. Boards

| Board (BOM13 name) | Role | Main parts **[files]** |
|---|---|---|
| `BBB` ("BeagleBoneBoard", control board V1.2) | cape on the BeagleBone Black; one micro-USB socket per reactor (`T0`–`T7`) | TCA9548APWR multiplexer `Mult1`, STWD100 watchdog `WD1`, NC7SZ175 D flip-flop `DL1`, TPS27081A load switch `Sw1`, MCP9808 `Thermometer` (the "external" `0x1b`), pull-ups 2.2 kΩ (`R2-x`) and 16 × 1.5 kΩ (`R3-x`) |
| `Side` (reactor main board V1.3) | power, PWM, LED, heater and stirrer drivers | 12 V jack `H1`, control micro-USB `H2`, pump micro-USB `H5`, PCA9685PW `PWM1`, TCA9803 buffer `B1`, LP2985-33 3.3 V regulator `Reg1`, TPS54427 buck `Reg2` (6 V), LuxiGen LZ7-04M100 multi-colour LED `LED1`, UV LED `LED2`, 2 × AD8534 quad op-amp `OA1-x`, 8 × ZXTN25100DG NPN `TR2-x`, 2 × AO3420 MOSFET `TR1-x` (heater, stirrer), heater socket `H3`, stirrer socket `H4`, sensor cable `H6` |
| `LaserMeasure` | sensor ring around the vial | DAC6571 DAC `DAC1`, MCP9808 `T1` (the "internal" `0x18`), LP2985-5.0 5 V regulator, sockets for the three breakouts |
| `LaserBreakout` | 650 nm laser | ADL-65052TL laser diode `L1`, OPA316 op-amp, MMBT4401 transistor; README: "laser diode with optical power regulation driving circuitry" |
| `SensorBreakoutAS7341` | spectrometer | AS7341, LP2985-1.8 1.8 V regulator |
| `IRSensor` | IR thermometer | MLX90614ESF-DCC (3 V version), LP2985-3.0 regulator |
| `Heater3` | heat plate | 4 × CRGP2512F100R (100 Ω, 2 W, 2512) |
| `Pump` | pump board, up to 4 pumps | PCA9685PW `PWM1`, 2 × DRV8848PWP dual H-bridge `MD1-x`, LP2985-33 regulator; pumps are 6 V DC peristaltic dosing pumps |
| (off-board) | stirrer | fan NMB 1604KL-01W-B30-B00 (Digi-Key P15605-ND), 2 magnets (Digi-Key 469-1061-ND) glued to it |

Part numbers: TCA9548APWR (296-34905-1-ND), TCA9803DGKR (296-47829-1-ND),
TPS27081ADDCR (296-34970-1-ND), STWD100NYWY3F (497-10058-ND),
AO3420 (785-1014-1-ND), DSS15U (1655-1928-1-ND), TPS54427DDAR
(296-30033-1-ND), LP2985-33DBVR (296-18476-1-ND), LZ7-04M100
(1537-1183-1-ND), DAC6571IDBVR (296-48525-1-ND), OPA316 (296-45326-1-ND),
DRV8848PWP (296-38514-5-ND). The UV LED (1807-1023-2-ND, "XR SMD") could
not be resolved.

## 2. Power

The power switching (watchdog, latch, load switch, which rails drop) is in
[hal.md 1.2, "Power switching"](hal.md#power-switching) and the watchdog's
use in [hal.md 8](hal.md#8-watchdog). Additions:

* **The 6 V rail is about 6.0 V.** `Reg2` is a TPS54427 synchronous buck
  converter (4.5–18 V in, 4 A, 650 kHz). Its feedback divider `R6-1`
  152 kΩ / `R7-1` 22.1 kΩ gives 0.765 V × (1 + 152/22.1) = 6.03 V
  **[files]**.
* `Reg1` (LP2985-33, 150 mA, with enable) makes the reactor's 3.3 V. The
  power-enable signal from the control board enables it, and it in turn
  enables the 6 V regulator, as hal.md says **[inferred]**.
* The **pump board** gets its supply through the pump micro-USB cable
  (`Side/H5`) and makes its own 3.3 V for its PCA9685 **[files]**. Per
  hal.md, its supply is cut with the reactor's 6 V **[inferred]**.
* The **sensor breakouts** each have their own LDO: 5 V on LaserMeasure,
  1.8 V for the AS7341 and 3.0 V for the MLX90614 **[files]**.

## 3. The I2C bus

```
BeagleBone I2C2 (P9_19 SCL, P9_20 SDA, /dev/i2c-2), 2.2 kΩ pull-ups
  │   on the control board, also: MCP9808 "external" thermometer 0x1b
  └─ TCA9548A @0x74 (control board, Mult1), RESET = P8_15 through 10 kΩ
       ├─ channel i (mask 1<<i) = slot Mi, 1.5 kΩ pull-ups per channel
       │    └─ micro-USB cable T<i> → reactor Side/H2
       │         └─ TCA9803 buffer (Side/B1)   [inferred: in the I2C path]
       │              ├─ 0x60 PCA9685 (Side)     LEDs, UV, heater, stirrer
       │              ├─ cable H5 → pump board:  0x61 PCA9685 (pumps)
       │              └─ cable H6 → LaserMeasure: 0x48 DAC6571 (broadcast),
       │                   0x18 MCP9808, 0x39 AS7341, 0x5a MLX90614
       └─ …8 channels
```

| Address | Chip | Board | Role | Notes |
|---|---|---|---|---|
| `0x74` | TCA9548A | control | multiplexer; slot `Mi` is channel `i` | A2=1, A1=A0=0 **[inferred]** from the address |
| `0x1b` | MCP9808 | control | "external" temperature: next to the BeagleBone; one value for all reactors | answers on every channel (hal.md) |
| `0x18` | MCP9808 | LaserMeasure (`T1`) | "internal" temperature, measured on the sensor ring around the vial; also the presence probe | **[files]** for the board |
| `0x5a` | MLX90614ESF-DCC | IRSensor | IR thermometer for the culture; its EEPROM ID words (SMBus commands `0x3C`–`0x3F`) are the reactor's identity | there is **no separate ID chip** **[files]** |
| `0x39` | AS7341 | SensorBreakoutAS7341 | 11-channel spectrometer | runs at 1.8 V |
| `0x48` | DAC6571 | LaserMeasure (`DAC1`) | laser setpoint | `0x48` is the DAC6571's **broadcast address**; its own address is `0x4C`/`0x4D` (A0). See section 4.5 |
| `0x60` | PCA9685 | Side (`PWM1`) | LEDs A–I, UV, heater, stirrer | prescale `0x03` |
| `0x61` | PCA9685 | Pump (`PWM1`) | pump H-bridge inputs | prescale `0x1E` |

* **PCA9685 sub-address 3.** At power-on SUBADR3 is `0xE8`, which is 7-bit
  `0x74`, the multiplexer's address. The legacy set-up therefore writes
  `0x04 = 0xE6` (`0x73`) and turns all-call (`0x70`) off in MODE1
  ([hal.md 4.2](hal.md#42-actuator-envelope)). `0x70`–`0x77` is the
  TCA9548A's address range **[files]**.
* **The reactor-side buffer.** Each Side board has a TCA9803, a 2-channel
  I2C buffer with level translation and an enable input. It sits next to
  the control and pump sockets (`H2`, `H5`), and its pins go to vias toward
  them. That it buffers the cable's I2C onto the reactor's bus is
  **[inferred]**; the copper was not traced through. hal.md's "no buffer or
  level shifter in between" is about the control board, and on the control
  board it holds; on the reactor side there is one.
* **GPIOs:** P8_11 / `gpio45` toggles the watchdog (reactor power), P8_15 /
  `gpio47` is the multiplexer RESET, P8_17 / `gpio27` is the latch's data
  input (control board V1.2). See
  [hal.md 1.2](hal.md#12-hardware), [section 8](hal.md#8-watchdog), and the
  bus tracing in [debugging/README.md](debugging/README.md).

## 4. Actuators

### 4.1 PWM chips

* f = 25 MHz / (4096 × (prescale + 1)) for the internal oscillator
  **[files]**:

  | Prescale | Frequency | Used for |
  |---|---|---|
  | `0x03` | 1526 Hz (the chip's maximum) | reactor chip |
  | `0x1E` | 197 Hz (nominally 200 Hz; the power-on default) | pump board |
  | `0xFF` | 24 Hz | the chip's minimum; only the diagnostics sweep |

  The files give no reason for either choice **[files]**. The reactor
  prescale is the chip's highest frequency, probably for flicker-free LEDs
  and the heater **[inferred]**. The pump board keeps the power-on default;
  since pumps are only ever fully on or off, its frequency hardly matters
  (below).
* **Level 1.0 is not quite DC.** A level is written as `ON = 0`,
  `OFF = int(level × 4095.99)`. Level 1.0 gives OFF = 4095, which leaves
  the output low for 1 of 4096 counts: 0.16 µs per period at 1526 Hz,
  1.2 µs at 197 Hz. Real full-on would need bit 4 of `ON_H`, which legacy
  never sets. This is harmless for every load here **[inferred]**.
* **After a power loss** the chip comes back with all outputs off and
  prescale `0x1E`. The HAL uses this to detect a power loss
  ([hal.md 7.4](hal.md#74-initialisation-boot_epoch-and-power-loss)).
* The outputs are totem-pole at 3.3 V (MODE2 default) **[files]**.

### 4.2 Reactor PCA9685 channel map

The channel number is (`LEDn_ON_L` − 6) / 4, taken from
`crates/chibio-hal/src/drivers/pca9685.rs` (legacy `sysItems`).

| Ch | Reg | Output | Load | Driver stage | Supply |
|---|---|---|---|---|---|
| 0 | `0x06` | `STIR` | fan (section 4.4) | AO3420 low-side `TR1-2` | 6 V |
| 1 | `0x0A` | `LEDC` 500 nm | LZ7 cyan die | op-amp and NPN current sink | 6 V (hal.md) |
| 2 | `0x0E` | `LEDA` 395 nm | LZ7 violet die | " | " |
| 3 | `0x12` | `LEDG` white | LZ7 cool-white die | " | " |
| 4 | `0x16` | `LEDB` 457 nm | LZ7 blue die | " | " |
| 5 | `0x1A` | `LEDD` 523 nm | LZ7 green die | " | " |
| 6 | `0x1E` | `LEDF` 623 nm | LZ7 red die | " | " |
| 7 | `0x22` | `LEDE` 595 nm | LZ7 amber die | " | " |
| 8 | `0x26` | `LEDH` 600 nm | not on BOM13 (LED board V2) | | |
| 10 | `0x2E` | `LEDI` 550 nm | not on BOM13 (LED board V2) | | |
| 14 | `0x3E` | `HEAT` | Heater3 plate | AO3420 low-side `TR1-1`, 4.99 Ω gate resistor `R5-1`, 10 kΩ pull-down | 12 V (hal.md) |
| 15 | `0x42` | `UV` | `LED2` | probably one of the NPN sinks | 12 V (hal.md) |

Channels 9, 11, 12 and 13 are unused.

### 4.3 LEDs and UV

* `LED1` is an LZ7-04M100 with seven dies **[files]**: violet 395, blue
  457, cyan 497, green 525, amber 595, red 624 nm and white 6500 K. These
  are exactly legacy's LEDs A–G (A 395, B 457, C 500, D 523, E 595, F 623,
  G white). So BOM13 is the **V1 LED board**. Legacy's V2 LEDs H (600 nm)
  and I (550 nm) are not in these files.
* There are eight NPN sinks (`TR2-1`…`TR2-8`), each driven by one op-amp
  channel (two AD8534 quads); seven of them have a 1 Ω emitter resistor
  (`R3-x`) **[files]**. This points to seven op-amp-controlled
  constant-current sinks for the LZ7 dies plus one for the UV LED
  **[inferred]**.
* The resistors 38.3 kΩ (`R2-x`), 10 kΩ and 1 MΩ (`R4-x`) suggest the PWM
  is divided down as the current setpoint. There are no per-channel filter
  capacitors in the BOM, so the LED current is probably chopped at 1526 Hz
  **[inferred]**. Which transistor serves which die, and the peak currents,
  were not traced.

### 4.4 Stirrer

* **Fan: NMB 1604KL-01W-B30-B00** (now 04010KA-05L-AA-00; Digi-Key
  P15605-ND, listed in `Additional Materials.xlsx`) **[files]**.
  * 40 × 40 × 10 mm, ball bearing.
  * **Rated 5 V** (operating range 4.5–5.5 V), 75 mA, 0.375 W, 4500 rpm.
  * **Two wires (red +, black −)**: no PWM input and no tach. The B30
    suffix is the variant without a lock or tach output.
  * Datasheet (distributor copy, NMB "04010KA (40 × 10L)", legacy part
    number 1604KL):
    <https://static.datasheets.com/doc/23100243-nmb-minebea-1604kl-04w-b39-b50-ds.pdf>
* **The fan has its own commutation IC** **[files]**. The datasheet lists
  "Motor Protection: Auto Restart/Polarity Protection". NMB states that the
  motor survives 72 h locked at rated voltage. The IC is not named.
* **Supply: the 6 V rail**, about 6.0 V, so the fan runs about 9 % above
  its maximum rated voltage **[files]**, **[inferred]** for the rail.
* **Driver stage [traced]** (top copper around `H4`):
  * `TR1-2` is an AO3420 MOSFET (20 V, 24 mΩ, Vgs(th) ≤ 1 V) switching the
    fan's "−" to ground (low side).
  * The gate is driven from PCA9685 channel 0 through `R5-2` (4.99 Ω), with
    `R1-6` (10 kΩ) as pull-down.
  * `D1-1` is a DSS15U Schottky (50 V, 1 A), anode on the drain and cathode
    on "+": a flyback diode across the fan.
  * `C4-2` (0.1 µF) is also across the fan.
  * Only one switch, no H-bridge: the stirrer cannot be reversed or braked
    actively.
* **No smoothing.** The 0.1 µF against the fan's roughly 70 Ω gives about
  7 µs, against a 655 µs PWM period. At duty below 1 the fan, including its
  IC's supply, sees 6 V chopped at 1526 Hz, with the diode clamping the
  off-phases near 0 V **[inferred]**. How a fan IC behaves when its supply
  is chopped is model-specific and unknown here; speed is not a defined
  function of duty.
* **Lock protection [unverified].** Single-phase fan ICs with
  "auto restart" typically detect a stalled rotor after about 0.3–0.7 s,
  switch the drive off for about 3–7 s (on:off about 1:10), and retry.
  Example: ROHM BD6985FVM-M, lock detection 0.47 s typical and restart
  4.7 s typical
  (<https://fscdn.rohm.com/en/products/databook/datasheet/ic/motor/fan/bd6985fvm-m-e.pdf>).
  A supply interruption longer than the IC's hold-up resets this state.
  Consequences **[inferred]**:
  * A stalled fan held at a constant level is driven only about 10 % of
    the time.
  * Pulses shorter than the lock-detection time, with gaps long enough to
    reset the IC, always get a full start.
* **Stuck bar.** At 4500 rpm the field turns about 75 times a second. A
  bar at rest or off centre can lock on only to a slowly turning field.
  This is the classic "decoupled stir bar": the usual remedy is stopping
  and restarting slowly. Bursts at 1.0 let the fan run up past that speed;
  very short pulses keep it slow. The freeing attempts and their results
  are in [measurements/stuck-stirrer](measurements/stuck-stirrer/plan.md).
* The legacy spin-up (1.0 for 1.5 s,
  [hal.md 4.3](hal.md#43-stirrer-spin-up)) brings the field to full speed
  at once. Whether that itself decouples bars is open **[inferred]**.

### 4.5 Laser (650 nm)

* The DAC is a **DAC6571**: 10-bit, single channel, buffered output, I2C
  **[files]** (<https://www.ti.com/lit/ds/symlink/dac6571.pdf>).
* The software writes to **`0x48`**. Per the datasheet, the device address
  is `1001 10 A0` (7-bit `0x4C` or `0x4D`), and `1001 000` (`0x48`) is the
  **broadcast address**, which every DAC6571 accepts whatever its A0
  **[files]**. So the writes work, but by broadcast. Since each reactor's
  bus has exactly one DAC6571, this makes no difference. A read at `0x48`
  would not be answered, so the DAC cannot serve as a presence probe
  **[inferred]**.
* **Data format.** Two bytes: `0 0 PD1 PD0 D9 D8 D7 D6`, then
  `D5 … D0 X X` **[files]**. The driver writes a 12-bit code as
  (code >> 8, code & 0xFF). This puts the code's top 10 bits into D9…D0,
  with PD = 00 (normal operation), so the DAC value is code / 4. The
  maximum code 1241 (sf 0.303) is 30 % of full scale **[inferred]**.
* The DAC output sets the operating point of the LaserBreakout. Its
  OPA316 and MMBT4401 drive the ADL-65052TL with optical power regulation
  (README). Whether the loop uses the diode's monitor photodiode was not
  traced. `Additional Notes.txt` warns that some suppliers' ADL65052TL
  stock is up to 10 % defective.

### 4.6 Pumps

* There are two **DRV8848** chips (4–18 V, two H-bridges each) on the pump
  board, one H-bridge per pump **[files]**.
* PCA9685 `0x61` drives the two inputs of each H-bridge: pump *n* uses
  channels 2(*n*−1) and 2(*n*−1)+1, registers `0x06 + 8(n−1)` and `+4`
  (`pca9685.rs`).
* Per the DRV8848 truth table, inputs 1/0 run the pump forward, 0/1 in
  reverse, and 0/0 is coast (outputs off). 1/1 (brake) is never used
  **[files]**.
* Only levels 0 and 1 are written, so the 197 Hz is irrelevant except for
  the 1.2 µs gap per period at level 1 (section 4.1).
* Supply of the bridges and pumps: the pump cable from the Side board,
  i.e. the 6 V rail **[inferred]**. The pumps are 6 V DC peristaltic
  dosing pumps (`Additional Materials.xlsx`, pump board sheet).

### 4.7 Heater

* `Heater3` carries four 100 Ω / 2 W resistors **[files]**. It is driven
  low-side by `TR1-1` (AO3420) from 12 V (hal.md).
* How the four resistors are connected was not traced. If they are in
  parallel (25 Ω), the plate takes about 0.48 A and 5.8 W at 12 V
  **[inferred]**.
* The power cut does not remove its 12 V (hal.md 1.2).

## 5. Where docs and files disagree or are open

* **Buffer on the reactor.** hal.md 1.2 says there is no buffer between the
  BeagleBone and the reactors. That holds for the control board, but each
  reactor has a TCA9803 buffer (`Side/B1`), very probably in its I2C path.
* **DAC address.** hal.md and legacy-architecture.md call `0x48` "the DAC".
  It is the DAC6571's broadcast address, not its device address
  (section 4.5).
* **Internal thermometer.** "Internal (board) thermometer" in hal.md: the
  `0x18` MCP9808 is on the LaserMeasure sensor ring (`T1`), not on the Side
  board.
* **Not resolved:** the UV LED part, the transistor of each LED channel and
  the LED currents, the heater resistors' arrangement, the fan IC's lock
  timing, and whether our device's boards match BOM13 (e.g. LED board V1
  versus V2).
