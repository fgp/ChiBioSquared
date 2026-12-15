# I2C vibration actuators for freeing a stuck stir bar (Chi.Bio H7 Expansion)

Constraints: H7 gives 12 V (unswitched), GND, 3.3 V (150 mA regulator, cut by the watchdog), SDA/SCL at 3.3 V.
Addresses already in use: 0x18, 0x39, 0x48, 0x4C, 0x5A, 0x60, 0x61, 0x70, 0x73, 0x74.

## Headline finding: the usual haptic driver collides with 0x5A

The whole TI DRV26xx family (DRV2605/DRV2605L/DRV2604/DRV2624/DRV2625) answers at **7-bit 0x5A, fixed**.
That address is already taken on the Chi.Bio bus (0x5A is the MLX90614 IR thermometer's default, which is
presumably what sits there). Without an address translator or a mux channel, none of the TI LRA/ERM drivers
or the Adafruit, SparkFun or Grove DRV2605L boards can go onto this bus.

## Driver ICs

| Part (maker) | 7-bit address | Supply | Actuators | Drive | Features | Conflict? |
|---|---|---|---|---|---|---|
| DRV2605L (TI) | 0x5A, fixed [1][2] | 2.0-5.2 V [1] | ERM, LRA | H-bridge, load ≥ 8 Ω at 5.2 V; over-current trips below ~4 Ω; Iq 0.5 mA, standby 4 µA [1] | 6 ERM + 1 LRA licensed TouchSense libraries (>100 effects), LRA auto-resonance 125-300 Hz, RTP / PWM / analog-in modes [1][3] | **Yes (0x5A)** |
| DRV2605 / DRV2604 (TI) | 0x5A (same family) [2] | ~2-5.2 V | ERM, LRA | as above | DRV2604 has RAM for its own waveforms instead of the library | **Yes (0x5A)** |
| DRV2625 (TI) | 0x5A, fixed; optional broadcast 0x58 [4] | 2.7-5.5 V [5] | ERM, LRA | up to 11 V max output [5]; Iq 2.5 mA idle [5] | waveform RAM, auto-resonance, closed loop | **Yes (0x5A)** |
| DRV2624 (TI) | 0x5A family (broadcast 0x58) [6] | 2.7-5.5 V [6] | ERM, LRA | similar to DRV2625 | LRA_ERM selectable, auto-calibration | **Yes (0x5A)** |
| DA7280 (Dialog/Renesas) | **0x4A**, fixed [7] (the DA7281 adds address pins, see next row) [8] | VDD 2.8-5.5 V, VDDIO 1.35-5.5 V [9][10] | ERM, LRA (wideband LRA 25 Hz-1 kHz) | 500 mA output [10] | closed-loop LRA resonance tracking (to 300 Hz), waveform memory, I2C / PWM / GPI triggers [9][10] | No |
| DA7281 (Renesas) | 4 addresses via ADDR_0/ADDR_1 pins [8] (exact table: datasheet §I2C) | as DA7280 | ERM, LRA | as DA7280 | as DA7280 | Depends on strap; check it does not land on 0x4C |
| DRV2667 (TI) | 0x59, fixed [11] | 3-5.5 V [12] | piezo only | integrated 105 V boost, 40-200 Vpp out [11][12] | FIFO/RAM waveform playback | No |
| BOS1901 (Boréas) | **SPI**, not I2C [13] | 3-5.5 V, up to 190 Vpp [13] | piezo | - | - | n/a |
| BOS1921 / BOS1931 (Boréas) | I3C, backward compatible with I2C (address not found) [14] | 3-5.5 V, 190 Vpp [14] | piezo | - | - | unknown |

The piezo drivers are of little use here: piezo haptic benders give µm-level displacement suited to
touch surfaces, not to shaking a 25 ml liquid-filled vial, and they need a 100-200 V output stage near the
culture.

Exciter (voice-coil) route: haptic drivers are not made for 4-8 Ω exciters at watt level. An
I2C-controlled class-D amplifier works instead, e.g. the **MAX9744** (Adafruit breakout): 5-12 V supply, 20 W
stereo, I2C volume control at 0x4B (0x4A or 0x49 via jumpers) [15]. No conflict, and it can run straight
from the 12 V rail. It still needs a signal source (a PWM or DAC tone generator), because I2C only sets the
volume.

## Ready-made breakout boards

| Board | Chip / address | Price / availability | Notes |
|---|---|---|---|
| Adafruit DRV2605L, #2305 (STEMMA QT) | DRV2605L, 0x5A [16][2] | $7.95, in stock [16] | VIN 3-5 V; **SDA/SCL pulled up with 10 k to VIN** [2], so on 5 V it drives the bus to 5 V. **Conflicts** |
| SparkFun Haptic Motor Driver, ROB-14538 | DRV2605L, 0x5A | $11.95 (stock inconsistent: in stock / backorder) [17] | **Conflicts** |
| Seeed Grove Haptic Motor, 105020011 | DRV2605L + motor, 0x5A [18] | ~$4.90 at Seeed, £6.50 Pi Hut [19] | 3.3-5 V, 750 mW max [18]. **Conflicts** |
| SparkFun Qwiic Haptic Driver DA7280, ROB-17590 | DA7280, 0x4A [7] | $16.95, in stock at SparkFun; DigiKey $11.57 [20][21] | built-in LRA (datasheet link names Vybronics G1040003D) [20]; Qwiic = 3.3 V |
| SparkFun DA7280 chip alone, COM-29759 | DA7280 | $1.60, in stock [10] | for a custom board |
| Adafruit MAX9744 20 W class-D amp | 0x4B / 0x4A / 0x49 [15] | not checked | for driving an exciter from 12 V |

No I2C haptic module from Pimoroni or M5Stack turned up in the search.

## Actuators (what shakes a vial hardest)

"Norm. amplitude" (Precision Microdrives) = acceleration on a 100 g test mass. The Chi.Bio vial plus
holder is of that order, so these figures compare directly.

| Actuator | Type | Supply | Current (running / start) | Vibration | Runs on 3.3 V rail < 150 mA? | Source |
|---|---|---|---|---|---|---|
| PMD 310-103, 10 mm coin | ERM | 3 V (max 3.6) | 58 mA typ / 106 mA typ start (150 max) | 1.3 G | Yes, marginal at start | [22] |
| Adafruit #1201 mini disc | ERM | 2-5 V | 60 mA @ 3 V, 100 mA @ 5 V | n/a | Yes | [23] |
| PMD C10-100, 10 mm | LRA, 175 Hz | 2 V rms | 67 mA | 1.5 G | Yes (driver + LRA, before overdrive) | [24] |
| Vybronics VG1040003D (SparkFun board's LRA) | LRA, 170 Hz | 2.5 V rms | **max 170 mA rms** | ≥ 1.8 Grms @ f0 (100 g jig) | **No**, can exceed 150 mA | [25] |
| PMD 307-103, 9 mm × 25 mm cylinder | ERM | 3 V (max 3.7) | 100 mA / **525 mA typ start (650 max)** | 7 G | **No**: start current far above 150 mA | [26] |
| PMD 324-104, 24 mm encapsulated | ERM | 5 V (max 6) | 62 mA / 155 mA typ start (200 max) | 6.4 G | No (needs 5 V); fine from a 5 V buck off 12 V | [27] |
| PMD 334-401, 34 mm "Uni Vibe" | ERM | 12 V (max 14.4) | 180 mA (320 mA max) / **2.7 A typ start (4.2 A max)** | 110 G normalised (≥ 6.7 G on a 1 kg load) | No; 12 V rail but heavy start surge | [28] |
| Dayton DAEX13CT-4, 13 mm coin exciter | voice coil | amp-driven, 3 W, 4 Ω (Re 3.6 Ω), Fs 650 Hz | ~0.9 A at 3 W | force not specified | No; needs a class-D amp | [29] |
| Dayton TT25-8 "Puck" | tactile transducer | amp-driven, 15 W RMS, 8 Ω (Re 7.7 Ω), 20-80 Hz, 70 mm dia | ~1.4 A rms at 15 W | force not given per unit | No; 12 V class-D amp | [30] |

Coin ERMs and 10 mm LRAs (1-2 G) are made to be felt on a phone. On a heavy holder they will shake the vial
very little. The 9 mm cylindrical ERM (7 G) and the 24 mm encapsulated ERM (6.4 G) are an order of
magnitude stronger for similar running current. The 34 mm 12 V motor and the exciters are far stronger
still, but they bring multi-amp surges, noise and mounting effort.

## Address conflicts

- **0x5A: all TI DRV26xx parts and every DRV2605L breakout (Adafruit, SparkFun, Grove). They conflict.**
  The fix would be an LTC4316-type address translator or a TCA9548A mux channel, if the existing 0x70-0x74
  device is such a mux.
- DRV2624/DRV2625 broadcast address 0x58: free, but disable broadcast anyway.
- DA7280 at 0x4A: free (neighbours 0x48 and 0x4C are taken). DA7281: pick the strap so that it does not land
  on 0x4C.
- DRV2667 at 0x59 and MAX9744 at 0x4B/0x4A/0x49: free.
- If a PCA9685 were used to PWM a MOSFET instead: its default all-call address is 0x70, which is already in
  use (likely the existing PCA9685s' all-call), so a new PCA9685 would also obey existing all-call writes.

## Recommendation

**Pick the DA7280 (SparkFun Qwiic Haptic Driver, ROB-17590, or the bare chip on a small board) driving a
stronger ERM, not the stock LRA. Power the driver from a small 5 V buck converter on the 12 V rail, not
from the 3.3 V regulator. Keep VDDIO and the I2C pull-ups at 3.3 V.**

Why:
- It is the only mainstream phone/wearable I2C haptic driver whose address (0x4A) is free on this bus.
  Every DRV2605L-based board collides with 0x5A.
- It drives ERMs and LRAs at up to 500 mA. ERM mode with a 3-5 V cylinder or encapsulated ERM (PMD 307-103
  at 7 G, or 324-104 at 6.4 G with up to 5 V drive) gives roughly 5× the shake of an LRA or coin. The DA7280's
  separate VDDIO (1.35-5.5 V) lets the power side run at 5 V while the logic stays at 3.3 V.
- Programmable patterns (pulses, bursts) and closed-loop LRA control are there if an LRA is tried first,
  e.g. with the SparkFun board's built-in one.

Risks:
- **3.3 V regulator budget.** Do not power the actuator from the 150 mA rail. The stock LRA can draw up
  to 170 mA rms, and the 7 G ERM starts at about 0.5 A, so either could brown out the rail. That rail also
  feeds the other I2C devices and is the watchdog-switched supply. If 3.3 V does power the driver, limit
  it to a coin ERM or a 10 mm LRA at about 60-70 mA. The upside of a 3.3 V supply is that the watchdog
  then kills the vibrator too; a 12 V-derived supply is not watchdog-switched, so the driver must fail
  quiet (DA7280 idles off when not commanded, but confirm).
- **5 V pull-ups.** Breakouts that tie pull-ups to VIN (Adafruit DRV2605L) would put 5 V on the
  BeagleBone's 3.3 V bus if powered from 5 V. Check the pull-up rail on any board.
- **12 V options** (34 mm ERM, exciter plus MAX9744) give the most force, but they bring 2.7-4 A start
  surges or ~1 A audio-amp currents on the 12 V rail shared with pumps, heater and stirrers. They are also
  audible, and they could couple vibration into neighbouring reactors and the OD/fluorescence optics.
  Vibrate only while measurements are paused.
- **Mounting.** A motor glued to the vial holder loses much of its energy into the heater block and frame.
  Clamp it firmly to the part that holds the vial. Vibration may also shift the vial optically, so take an
  OD measurement after shaking, not during.
- **Does shaking free a magnetically pinned bar?** It is plausible, but untested. A few seconds of 5-7 G at
  150-250 Hz may unstick a bar held by friction. It will not overcome a bar pulled off-centre by the magnet.
  Bench-test before committing to hardware.

## Sources

1. TI DRV2605L datasheet SLOS854D (supply, load, Iq, LRA range, address): https://www.ti.com/lit/ds/symlink/drv2605l.pdf ; product page https://www.ti.com/product/DRV2605L
2. Adafruit DRV2605L guide (0x5A, pull-ups to VIN): https://learn.adafruit.com/adafruit-drv2605-haptic-controller-breakout/pinouts ; TI E2E (address fixed): https://e2e.ti.com/support/motor-drivers/f/motor-drivers-forum/994996/drv2605l-is-there-a-drv2605-alternative-that-allows-configuration-of-the-i2c-address
3. TI DRV2605L product page (libraries, auto-resonance): https://www.ti.com/product/DRV2605L
4. DRV2625 datasheet, address: https://www.ti.com/document-viewer/lit/html/SLOS879C/GUID-71074C7D-70EB-4494-BCAC-10EDC18CF0C2
5. DRV2625 product page / datasheet: https://www.ti.com/product/DRV2625 , https://ti.com/document-viewer/DRV2625/datasheet/specifications
6. DRV2624 datasheet SLOS893D: https://www.ti.com/document-viewer/lit/html/SLOS893
7. SparkFun DA7280 Arduino library, `DEF_ADDR 0x4A`: https://github.com/sparkfun/SparkFun_Qwiic_Haptic_Driver_DA7280_Arduino_Library/blob/main/src/Haptic_Driver.h
8. Renesas DA7281 (multiple I2C addresses): https://www.renesas.com/en/products/da7281
9. Renesas DA7280 daughterboard manual / datasheet: https://renesas.com/en/document/mat/um-ha-003-da7280-daughterboard-user-manual , https://cdn.sparkfun.com/assets/a/e/d/1/9/da7280_datasheet_3v0.pdf
10. SparkFun DA7280 chip COM-29759: https://www.sparkfun.com/haptic-driver-da7280-smd.html
11. TI DRV2667 datasheet (0x59, 105 V boost): https://ti.com/document-viewer/DRV2667/datasheet
12. TI DRV2667 product page: https://www.ti.com/product/drv2667
13. Boréas BOS1901 (SPI, 3-5.5 V, 190 Vpp): https://www.boreas.ca/products/bos1901-piezo-haptic-driver , https://www.mouser.co.uk/boreas-bos1901-drivers
14. Boréas BOS1921 (I3C/I2C): https://www.mouser.in/en/new/boreas-technologies/boreas-bos1921-piezo-haptic-drivers/
15. Adafruit MAX9744 digital control: https://learn.adafruit.com/adafruit-20w-stereo-audio-amplifier-class-d-max9744/digital-control
16. Adafruit DRV2605L #2305: https://www.adafruit.com/product/2305
17. SparkFun ROB-14538: https://www.sparkfun.com/sparkfun-haptic-motor-driver-drv2605l.html
18. Seeed Grove Haptic Motor wiki: https://wiki.seeedstudio.com/Grove-Haptic_Motor/
19. Grove price: https://files.seeedstudio.com/Bazaar/product_pdf/105020011.pdf , https://thepihut.com/products/grove-haptic-motor
20. SparkFun Qwiic Haptic Driver DA7280: https://www.sparkfun.com/sparkfun-qwiic-haptic-driver-da7280.html
21. DigiKey 17590: https://www.digikey.com/en/products/detail/sparkfun-electronics/17590/14302545
22. PMD 310-103 datasheet: https://precisionmicrodrives.com/cdn/catalog_product/89437681-576e-46e1-97cf-5ae185adeb1c/310-103-datasheet.pdf
23. Adafruit vibrating mini motor disc #1201: https://www.adafruit.com/product/1201
24. PMD C10-100 LRA datasheet: https://www.precisionmicrodrives.com/datasheets/C10-100%20-%20datasheet-006.pdf
25. Vybronics VG1040003D datasheet: https://e2e.ti.com/cfs-file/__key/communityserver-discussions-components-files/38/Vybronics_2D00_VG1040003D_2D00_datasheet.pdf ; DigiKey https://www.digikey.co.uk/en/products/detail/vybronics-inc/VG1040003D/10285886
26. PMD 307-103 datasheet: https://precisionmicrodrives.com/cdn/catalog_product/9dc0bf59-6344-4980-8545-d6e9d603a90d/307-103.pdf
27. PMD 324-104 datasheet: https://precisionmicrodrives.com/cdn/catalog_product/ddb19c06-c7da-46fc-9003-b7d636d6e1e5/324-104.pdf
28. PMD 334-401 datasheet: https://precisionmicrodrives.com/cdn/catalog_product/85ea5173-e218-43d2-aaac-ca7db3589865/334-401-datasheet.pdf
29. Dayton DAEX13CT-4: https://daytonaudio.com/product/1172/daex13ct-4-coin-type-13mm-exciter-3w-4-ohm
30. Dayton TT25-8: https://daytonaudio.com/product/1104/tt25-8-puck-tactile-transducer-mini-bass-shaker ; https://www.parts-express.com/Dayton-Audio-TT25-8-PUCK-Tactile-Transducer-Mini-Bass-Shake-300-386

Not verified: the exact DA7281 address table, the BOS1921 address, the DRV2604 address (assumed to match the
family), and M5Stack/Pimoroni offerings. The currents for the exciters (≈ √(P/R)) are computed, not taken from datasheets.
