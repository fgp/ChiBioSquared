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

No schematic is public. The main source is the published manufacturing
files, **BOM13.zip**
(<https://chi.bio/wp-content/uploads/2021/05/BOM13.zip>; reactor "Side"
board V1.3, control board V1.2). The older **BOM9.zip**
(<https://chi.bio/wp-content/uploads/2019/09/BOM9.zip>, "V1.0") was
compared with it (section 6). These are the files used:

| File in BOM13.zip | Contents |
|---|---|
| `PCB Files/Assembly PCBs/<board>/BOM/Bill of Materials-<board>.xlsx` | per-board BOM with designators and Digi-Key part numbers |
| `PCB Files/Assembly PCBs/<board>/Pick Place/*.csv` | part positions (used to see which parts sit together) |
| `PCB Files/Assembly PCBs/Side/Job1.PDF` | Altium layer print of the Side board (silkscreen, copper); used to trace the stirrer stage |
| `PCB List.xlsx`, `Additional Materials.xlsx`, `Additional Notes.txt` | list of boards; off-board parts (fan, magnets, pumps, power supply) |
| `PCB Files/Assembly PCBs/Side/SideTop.jpg` | photo of an assembled Side board (the same photo in BOM9 and BOM13) |

The other sources:

* **The paper:** Steel et al. 2020, PLoS Biol 18(7): e3000794,
  doi:10.1371/journal.pbio.3000794 (PMC7419009). Its hardware description
  is in the supplement S1 Data (sections S1A–S1S). The paper gives no part
  numbers for the fan, the UV LED or the chips.
* **The legacy `app.py`:** <https://github.com/HarrisonSteel/ChiBio>. Its
  register map comments say which LED exists on which LED version. The
  HarrisonSteel GitHub account has no hardware repository.

Digi-Key numbers were resolved to manufacturer parts on digikey.com
(December 2026). Each fact carries a mark, as in hal.md:

| Mark | Meaning |
|---|---|
| **[files]** | read from the manufacturing files or a datasheet; not measured on our device |
| **[paper]** | stated in the paper or its supplement S1 Data |
| **[traced]** | followed on the copper: by eye in `Side/Job1.PDF`, or by a netlist computed from the Gerber copper layers and drill files (pads located from the pad labels in `Job1.PDF`, snapped to the Gerber pad flashes) |
| **[device]** | observed on our device |
| **[inferred]** | concluded from the above, not confirmed |
| **[unverified]** | typical for this kind of part; no source for this exact part |

## 1. Boards

| Board (BOM13 name) | Role | Main parts **[files]** |
|---|---|---|
| `BBB` ("BeagleBoneBoard", control board V1.2) | cape on the BeagleBone Black; one micro-USB socket per reactor (`T0`–`T7`) | TCA9548APWR multiplexer `Mult1`, STWD100 watchdog `WD1`, NC7SZ175 D flip-flop `DL1`, TPS27081A load switch `Sw1`, MCP9808 `Thermometer` (the "external" `0x1b`), pull-ups 2.2 kΩ (`R2-x`) and 16 × 1.5 kΩ (`R3-x`) |
| `Side` (reactor main board V1.3) | power, PWM, LED, heater and stirrer drivers | 12 V jack `H1`, control micro-USB `H2`, pump micro-USB `H5`, PCA9685PW `PWM1`, TCA9803 buffer `B1`, LP2985-33 3.3 V regulator `Reg1`, TPS54427 buck `Reg2` (6 V), LuxiGen LZ7-04M100 multi-colour LED `LED1`, RayVio XR-series 280 nm UV LED `LED2`, 2 × AD8534 quad op-amp `OA1-x`, 8 × ZXTN25100DG NPN `TR2-x`, 2 × AO3420 MOSFET `TR1-x` (heater, stirrer), heater socket `H3`, stirrer socket `H4`, sensor cable `H6` |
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
DRV8848PWP (296-38514-5-ND).

The UV LED (1807-1023-2-ND, footprint "XR SMD") is no longer listed at
Digi-Key. The paper names a 280 nm UV LED "developed by RayVio" (FWHM
12 nm, about 120°, forward voltage about 7 V) **[paper]**. RayVio's
package family is called XR, which matches the footprint **[inferred]**.
The exact part number is not known.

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
* The **sensor breakouts** each have their own LDO: 5 V on LaserMeasure
  (for the laser), 1.8 V for the AS7341 and 3.0 V for the MLX90614
  **[files]**, **[paper]**.
* **The 12 V supply** is an external adapter per reactor, into `Side/H1`.
  The BOM asks for "12V 3A supply (36W) minimum" (`Additional
  Materials.xlsx`) **[files]**; the adapters on our device are not checked.
  Rough load at 12 V: heater 0.48 A, UV about 0.08 A, the 6 V buck at its
  2 A limit about 1.1 A, so about 1.7 A at most, which leaves about 1.3 A
  **[inferred]**.
* **Which rail feeds what [paper]:**
  * 6 V ("max output 2A"): the visible LEDs, the fan and the pumps.
  * 12 V directly: the heater and the UV LED.
  * 3.3 V: the PCA9685 and the enable signals.
* **Sensor cable `H6`** carries, in pin order, 12 V, GND, 3.3 V, SDA, OF
  and SCL **[traced]**.
  * OF is the power-enable net, described below.
  * The LaserMeasure end is labelled "OF SDA 3.3V 12V / SCL GND".
  * The sensor ring makes 5 V from the 12 V (LP2985-5.0). That 5 V feeds
    the laser and the AS7341 and IR breakouts, which have their own LDOs
    **[traced]**.
* **Power enable and overflow.** Control micro-USB `H2` pin 5 is the
  power-enable signal from the control board's latch. It goes through
  38.3 kΩ (`R2-8`; `R2-9` 38.3 kΩ to GND) to the EN pin of `Reg1`, the
  3.3 V LDO. It also goes out on `H6` pin 5 ("OF") to the overflow
  connector `H5` ("OF", "GND") of LaserMeasure **[traced]**.
  * The paper's **moisture rings** "disable the 3.3 V rail" **[paper]**.
    So liquid bridging OF to GND pulls EN low, and the reactor loses its
    3.3 V and, through `R1-4` and the 6 V regulator's EN, its 6 V
    **[inferred]**.
  * To the software this looks exactly like a watchdog power cut of that
    one reactor **[inferred]**.

## 3. The I2C bus

```
BeagleBone I2C2 (P9_19 SCL, P9_20 SDA, /dev/i2c-2), 2.2 kΩ pull-ups
  │   on the control board, also: MCP9808 "external" thermometer 0x1b
  └─ TCA9548A @0x74 (control board, Mult1), RESET = P8_15 through 10 kΩ
       ├─ channel i (mask 1<<i) = slot Mi, 1.5 kΩ pull-ups per channel
       │    └─ micro-USB cable T<i> → reactor Side/H2 (pin 1 SDA, 2 SCL)
       │         ├─ 0x60 PCA9685 (Side)       LEDs, UV, heater, stirrer
       │         ├─ cable H6 → LaserMeasure:  0x48 DAC6571 (broadcast),
       │         │      0x18 MCP9808, 0x39 AS7341, 0x5a MLX90614
       │         ├─ H7 "Expansion" (unused, section 8)
       │         └─ TCA9803 buffer (Side/B1, V1.3 only)
       │              └─ cable H5 → pump board: 0x61 PCA9685 (pumps)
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
* **The reactor-side buffer buffers only the pump board [traced].** Each
  Side board V1.3 has `B1`, a TCA9803 2-channel I2C buffer.
  * Its A side (pins 2 SCLA, 3 SDAA) is on the reactor's own bus: control
    cable `H2`, PCA9685 `0x60`, sensor cable `H6`, expansion `H7`.
  * Its B side (pins 7 SCLB, 6 SDAB) goes only to the pump cable `H5`
    (pins 2 and 1).
  * VCCA and VCCB are both 3.3 V. EN (pin 5) is pulled up to 3.3 V by
    `R1-23` (10 kΩ), so it is always enabled.
  * BOM9 (Side V1.0) has no `B1`, `C4-4` or `R1-23` **[files]**. There the
    pump board presumably hangs directly on the reactor bus.

  So the control board's bus reaches the PCA9685 and the sensor ring
  unbuffered, as hal.md 1.2 says. Only the pump board, at the end of its
  own cable, is behind a buffer.
* **Micro-USB pin use [traced]** (only the five signal pads; the shell is
  GND):

  | Pin | `H2` control cable | `H5` pump cable |
  |---|---|---|
  | 1 | SDA | SDA (buffered) |
  | 2 | SCL | SCL (buffered) |
  | 3 | GND | GND |
  | 4 | not connected | not connected |
  | 5 | power enable (in) | 6 V (out) |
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
| 1 | `0x0A` | `LEDC` 500 nm | LZ7 cyan die (V1 and V2) | op-amp and NPN current sink, 1 Ω, about 0.68 A peak | 6 V **[paper]** |
| 2 | `0x0E` | `LEDA` 395 nm | LZ7 violet die (V1 only) | " | " |
| 3 | `0x12` | `LEDG` white | LZ7 cool-white die (V1 only) | " | " |
| 4 | `0x16` | `LEDB` 457 nm | LZ7 blue die (V1 and V2) | " | " |
| 5 | `0x1A` | `LEDD` 523 nm | LZ7 green die (V1 and V2) | " | " |
| 6 | `0x1E` | `LEDF` 623 nm | LZ7 red die (V1 and V2) | " | " |
| 7 | `0x22` | `LEDE` 595 nm | LZ7 amber die (V1 only) | " | " |
| 8 | `0x26` | `LEDH` 600 nm | V2 only | (V2 not published) | |
| 10 | `0x2E` | `LEDI` 550 nm | V2 only | | |
| 12 | `0x36` | (`LEDJ`) | V2 only, "same colour as LEDI", never driven by legacy or the HAL | | |
| 14 | `0x3E` | `HEAT` | Heater3 plate, 25 Ω | AO3420 low-side `TR1-1`, 4.99 Ω gate resistor `R5-1`, 10 kΩ pull-down | 12 V **[paper]** |
| 15 | `0x42` | `UV` | `LED2`, 280 nm | op-amp and NPN sink `TR2-8`, 40.2 Ω `R9-1`, about 80 mA peak **[traced]** | 12 V **[paper]**, **[traced]** |

* On the V1.3 Side board, PCA9685 pins 15–20 (channels 8–13) are bare pads
  with no copper attached **[traced]** (section 8).
  * So legacy's `LEDH`, `LEDI` and `LEDJ` (channels 8, 10 and 12) drive
    nothing on this board.
  * The V2 LED version must be a different, unpublished Side-board layout
    (section 6).
* The V1/V2 column comes from legacy `app.py`'s register-map comments
  ("Only Led1", "Only Led2", "Both LEDs common") **[files]**.
* Which `TR2-x` serves which die was not traced; the software does not
  need it.

### 4.3 LEDs and UV

* `LED1` is an LZ7-04M100 with seven dies **[files]**: violet 395, blue
  457, cyan 497, green 525, amber 595, red 624 nm and white 6500 K. These
  are exactly legacy's LEDs A–G (A 395, B 457, C 500, D 523, E 595, F 623,
  G white). So BOM13 is LED version 1 (**V1**). Legacy's V2 LED (H
  600 nm with 80 nm FWHM, I 550 nm with 105 nm FWHM, and J, "same colour
  as LEDI") is not in any published file (section 6).
* **Current sinks [files], [paper].**
  * There are eight NPN transistors (`TR2-1`…`TR2-8`, ZXTN25100DG,
    100 V, 3 A), each driven by one op-amp channel (two AD8534 quads).
  * The PCA9685 output (3.3 V PWM) is divided by 38.3 kΩ (`R2-x`) and
    10 kΩ (`R1-7`… to GND) to 3.3 × 10/48.3 = 0.68 V at duty 1
    **[traced]** for channel 1. The paper: the PWM input is "scaled to
    [0, 0.7] V".
  * **`R4-x` (1 MΩ)** goes from the LED's supply into the op-amp's
    inverting input, which is fed back from the emitter through 10 kΩ
    **[traced]** (`R4-1`/`R1-15` on one visible channel, `R4-8`/`R1-22` on
    the UV).
    * This adds an offset of about supply × 10 k / 1 M: 0.06 V on the 6 V
      channels, 0.12 V on the 12 V UV channel.
    * The offset holds each sink firmly off at duty 0, and lowers the peak
      current slightly, to about 0.6 A **[inferred]**.
  * The op-amp makes the emitter voltage follow this setpoint. The visible
    dies have 1 Ω emitter resistors (`R3-1`…`R3-7`), so they get **about
    0.68 A peak**; the paper says about 0.7 A.
  * There is no filter, so the current is chopped at 1526 Hz and the mean
    current is about duty × 0.68 A **[inferred]**.
  * The paper also says the optical output is up to about 500 mW per die,
    the total "should be maintained below 1.5W", and PWM can run "from
    200 Hz to 1.5 KHz".
* **UV.** `LED2` is a 280 nm (UV-C) RayVio LED with about 7 V forward
  voltage, powered "directly from the 12V rail" **[paper]**.
  * The circuit **[traced]**:
    * The anode is on 12 V and the cathode on the collector of `TR2-8`.
    * The emitter has 40.2 Ω (`R9-1`) to GND.
    * The setpoint is PCA9685 pin 22 (channel 15) **undivided** at the
      op-amp's non-inverting input (OA1-2 pin 12), with only `R1-14` (10 kΩ)
      as pull-down.
  * Peak current ≈ (3.3 V − 0.1 V offset) / 40.2 Ω ≈ **80 mA**
    **[inferred]** from the traced values. The mean is duty × 80 mA.
  * A 280 nm LED is **germicidal UV-C**, not the 365–405 nm "UV" one might
    assume.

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
  "Motor Protection: Auto Restart/Polarity Protection". The IC is not named.
  NMB's fan catalog (MinebeaMitsumi "Fan Motor Catalog", 2024-07,
  <https://cdn.nmbtc.com/uploads/2025/04/202407-fan-motor-catalog-pdf.pdf>,
  general specifications and PWM notes) adds:
  * burnout protection: no burnout when "restricted for 72 hours at the
    rated voltage", by a "current cut-off automatic restoration function";
  * reverse connection at rated voltage does no damage;
  * **NMB advises against PWM on the supply:** switching the supply on and
    off frequently "may cause to generate excessive voltage inside the
    fan, and to destroy its electronic circuit" (contact NMB first). Legacy
    and the rewrite do exactly that (1526 Hz low-side PWM, and the
    stuck-mode pulse trains); the flyback diode `D1-1` and `C4-2` clamp
    the fan's terminals, not its inside.
  * The datasheet's footnote "Locked Rotor/Tach Available": the series
    exists with a lock-alarm or tach wire (3 wires; open collector/drain,
    ≤ 5 mA). Such a variant would show a stall directly, if a free input
    read it. No timing for lock detection or restart, no start voltage
    or start current is given.
* **Supply: the 6 V rail**, about 6.0 V, so the fan runs about 9 % above
  its maximum rated voltage. The paper says the fan is on the 6 V rail
  **[paper]**, and the regulator gives 6.03 V **[files]**.
* **Driver stage [traced]** (top copper around `H4`):
  * `TR1-2` is an AO3420 MOSFET (20 V, 24 mΩ, Vgs(th) ≤ 1 V) switching the
    fan's "−" to ground (low side).
  * The gate is driven from PCA9685 channel 0 through `R5-2` (4.99 Ω), with
    `R1-6` (10 kΩ) as pull-down.
  * `D1-1` is a DSS15U Schottky (50 V, 1 A), anode on the drain and cathode
    on "+": a flyback diode across the fan.
  * `C4-2` (0.1 µF) is also across the fan.
  * Only one switch, no H-bridge: the stirrer cannot be reversed or braked
    actively. The paper says the fan is driven "through an H-bridge motor
    driver" **[paper]**. That matches neither BOM9 nor BOM13, where the
    only H-bridges are the pump board's DRV8848s (section 5).
* **No smoothing.** The 0.1 µF against the fan's roughly 70 Ω gives about
  7 µs, against a 655 µs PWM period. At duty below 1 the fan, including its
  IC's supply, sees 6 V chopped at 1526 Hz, with the diode clamping the
  off-phases near 0 V **[inferred]**. How a fan IC behaves when its supply
  is chopped is model-specific and unknown here; speed is not a defined
  function of duty.
* **Lock protection [unverified].** NMB publishes no timing for this fan
  and does not name its IC. No NMB application note with figures was
  found. Typical values:
  * Single-phase fan ICs detect a stalled rotor after about 0.3–0.7 s,
    switch the drive off for about 3–7 s (on:off about 1:10 to 1:12), and
    retry.
    * ROHM BD6985FVM-M: lock detection 0.47 s, restart 4.7 s typical
      (<https://fscdn.rohm.com/en/products/databook/datasheet/ic/motor/fan/bd6985fvm-m-e.pdf>).
    * Diodes ZXBM1017: 0.56 s on, 6.8 s off.
  * Fan makers describe the same cycle, e.g. CUI: "cut off the drive
    current within two to six seconds and restart automatically after a few
    seconds".
  * A supply interruption longer than the IC's hold-up resets this state.
  Consequences **[inferred]**:
  * A stalled fan held at a constant level is driven only about 10 % of
    the time.
  * Pulses shorter than the lock-detection time, with gaps long enough to
    reset the IC, always get a full start.
* **Stuck bar.** The bar does not decouple: the magnets couple bar and
  fan so strongly that a stuck bar holds the fan still too (user,
  2026-12-16). A pinned bar (static friction, pulled hard against the vial
  bottom) is more than the fan's starting torque can tear loose; a turning
  one needs only sliding friction, so bars stick only when they stop.
  Idling instead of stopping avoids it (stuck-stirrer run 23). Weaker
  coupling (a larger gap) might let the fan slip and spin up instead;
  untested. The freeing attempts and their results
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
* Supply of the bridges and pumps: the 6 V rail through the pump cable
  from the Side board **[paper]**. The pumps are 6 V DC peristaltic dosing
  pumps (`Additional Materials.xlsx`, pump board sheet), "up to 1 mL/s",
  reversible **[paper]**.

### 4.7 Heater

* `Heater3` carries four 100 Ω / 2 W resistors (CRGP2512F100R)
  **[files]**, "arranged in parallel": 25 Ω, on the 12 V rail in series
  with a MOSFET **[paper]**. The MOSFET is the AO3420 `TR1-1`, switching
  the low side **[files]**.
* At duty 1 that is 12 V / 25 Ω = 0.48 A and 12² / 25 = **5.8 W** (1.4 W
  per resistor, within their 2 W) **[inferred]**. The power is
  proportional to duty.
* The paper gives "approximately 3W" maximum and about 2.0 °C/min for
  20 mL **[paper]**. That is about half the calculated value; the reason
  is unknown (supply sag, wiring, or a measured rather than nominal figure)
  **[inferred]**.
* The heat reaches the copper pad through vias on "the ground side of each
  resistor" **[paper]**.
* The power cut does not remove its 12 V (hal.md 1.2).

## 5. Where docs and files disagree

* **Buffer on the reactor.** hal.md 1.2's "no buffer" holds for the path
  to the reactor's own chips. On a V1.3 reactor the pump board's PCA9685
  `0x61` sits behind a TCA9803 buffer (`Side/B1`) (section 3).
* **LEDs H, I, J.** Legacy and the HAL drive channels 8, 10 and 12 for
  V2 boards. On the published V1.3 Side board these PCA9685 pins are not
  connected (section 4.2).
* **Stirrer driver.** The paper (S1C) says the fan is driven through an
  H-bridge. Both published Side boards (V1.0 and V1.3) drive it with one
  low-side MOSFET and a flyback diode. The pump board has H-bridges, the
  stirrer does not.
* **Heater power.** The paper's "approximately 3W" against the 5.8 W
  calculated for 25 Ω at 12 V (section 4.7).
* **DAC address.** hal.md and legacy-architecture.md call `0x48` "the DAC".
  It is the DAC6571's broadcast address, not its device address
  (section 4.5).
* **Internal thermometer.** "Internal (board) thermometer" in hal.md: the
  `0x18` MCP9808 is on the LaserMeasure sensor ring (`T1`), not on the Side
  board.

## 6. Board revisions and how to tell them apart

| Board | Versions known | How to tell |
|---|---|---|
| Control board | V1.1 (BOM9), V1.2 (BOM13) | silkscreen on the underside, and `Sw1` next to P9 pins 1–4 on V1.2 ([hal.md 1.2](hal.md#control-board-versions)). Ours behaves like V1.2 **[device]** |
| Side (reactor) board | V1.0 (BOM9), V1.3 (BOM13) | V1.3 has the 8-pin TCA9803 `B1` with `C4-4` and `R1-23` between the control and pump micro-USB sockets; V1.0 has none of them. The stirrer's Schottky changed from DSS16U (60 V) to DSS15U (50 V); nothing else in the BOM changed **[files]**. Software cannot tell them apart: the buffer (pump board only) is transparent |
| LED version | V1 (LZ7-04M100: A–G), V2 (B, C, D, F plus H, I, J) | the LED is soldered on the Side board, so the "LED board version" is a Side-board variant. V1.3 does not route channels 8, 10 and 12 at all **[traced]**, so V2 is a different, unpublished Side layout **[inferred]**. Legacy, and the HAL ([hal.md 7.4](hal.md#74-initialisation-boot_epoch-and-power-loss)), flash LEDH and LEDG at 0.1 and look at `nm583`. All four of our reactors detected V1 **[device]** ([measurements/stuck-stirrer/README.md](measurements/stuck-stirrer/README.md), run 4) |

* The V2 LED's H (600 nm, 80 nm FWHM) and I (550 nm, 105 nm FWHM) are much
  broader than LED dies. They look like phosphor-converted amber and lime
  dies of another LZ7 variant **[inferred]**.
* The other boards (Pump, LaserMeasure, LaserBreakout, IRSensor,
  SensorBreakoutAS7341, Heater3) have identical BOMs in BOM9 and BOM13
  **[files]**.

## 7. Still open

* The exact UV LED part.
* The transistor of each visible LED die. The software does not need it.
* The fan IC's real lock timing.
* The heater power discrepancy against the paper.
* The LED board V2 layout.

## 8. Spare connectors and pins

The netlist was computed from the Gerber copper and drill files of the Side
board V1.3, the LaserMeasure board and the pump board **[traced]**.

### Spare connector

**`Side/H7` "Expansion" is the one unused connector.**
* It is a 5-pin Mini CT, Digi-Key A98684-ND, at board position (9, 79) mm
  near the 6 V regulator **[files]**.
* Digi-Key A98684-ND is TE/AMP **292207-5**: a vertical through-hole header
  with **male pins**, 1.50 mm pitch. The mating cable side is the receptacle
  housing **353908-5** (from Digi-Key's related parts), with Mini CT
  receptacle crimp contacts **353918-1** or **353907-1** (28–24 AWG, from
  distributor listings; not tried). Ready-made: TE **2058943-4**, a 5-way
  Mini CT receptacle with 158.8 mm unterminated leads (RS 686-1053 /
  165-0488; wire gauge and fit not checked).
* It is in the BOM, and in `SideTop.jpg` its five pins are soldered with
  the body presumably on the underside **[files]**.
* Nothing in the standard assembly plugs into it.

| `H7` pin | Net |
|---|---|
| 1 | 12 V (the reactor's supply input, unswitched) |
| 2 | GND |
| 3 | 3.3 V from `Reg1` (LP2985, 150 mA, shared with the reactor's chips), switched by the watchdog / overflow enable |
| 4 | SDA of the reactor's own bus (unbuffered, same segment as `0x60`) |
| 5 | SCL of the reactor's own bus |
| (6th hole) | plated hole with no connection (footprint peg) |

* So `H7` is an **I2C expansion port** on each reactor's multiplexer
  channel, with 3.3 V and 12 V.
* A device plugged in there appears at its own address in that reactor's
  slot. It must not use `0x18`, `0x39`, `0x48`/`0x4C`, `0x5a`, `0x60`,
  `0x61`, `0x70` (PCA9685 all-call, disabled by the HAL), `0x73`
  (SUBADR3) or the multiplexer's `0x74` **[inferred]**.
* It loses its 3.3 V with the reactor (watchdog, overflow), but not its
  12 V **[inferred]**.

### No other spare connectors

* **Side `H2` / `H5` (micro-USB):** pin 4 is not connected on either
  **[traced]**.
* **Side `H6`:** all six pins are used (section 2).
* **LaserMeasure `H1`–`H5`:** all pins are used **[traced]**:
  * `H2`, laser: GND, DAC output, 5 V.
  * `H3`, AS7341: SCL, SDA, GND, 5 V.
  * `H4`, IR: 5 V, GND, SDA, SCL.
  * `H5`, overflow: OF, GND.
* **Breakouts and heater:** the AS7341 and IR breakouts have 4-pin headers
  with only power, GND, SDA and SCL. Heater3 has two wires **[files]**.

### Spare outputs: are they reachable?

| Spare | Reachable on a connector or pad? |
|---|---|
| PCA9685 `0x60` channels 8–13 (pins 15–20) | **No.** Bare pads with no track or via **[traced]** |
| PCA9685 `0x61` (pump) channels 8–15 (pins 15–22) | **No.** Bare pads **[traced]**. Channels 0–7 go to the two DRV8848s; the address pins are A0 = 3.3 V, A5 = 3.3 V, others GND, which gives `0x61` |
| AS7341 INT / GPIO | **No.** The breakout's 4-pin header carries only power, GND, SDA and SCL **[files]** (pin count), **[traced]** (LaserMeasure side). The breakout copper itself was not traced |
| MCP9808 `0x18` Alert (pin 3) | **No.** Unconnected pad on LaserMeasure **[traced]**. A2–A0 are on GND (`0x18`) |
| DAC6571 A0 | on GND, so its own address is `0x4C` **[traced]** |

The only way to get at a spare PWM channel would be soldering to the IC
pin. The only spare interface is the I2C/power port `H7`.

