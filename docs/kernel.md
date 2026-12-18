# BeagleBoard 4.19.94-ti-r61 vs upstream v4.19.94 vs Debian buster (4.19.316-1): I2C and what the Chi.Bio needs

Research of 2026-12-17/18 (for the OS image, docs/DEVELOPMENT.md "OS image";
the kernel in hal.md). The kernel on the device and in the OS image is the
one of the 2021 Chi.Bio OS image: `/boot/vmlinuz-4.19.94-ti-r61`, sha256
`0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8` on both,
`/proc/version`: `Linux version 4.19.94-ti-r61 (root@Glennis) (gcc 8.3.0 ARM
8.3-2019.03) #2 SMP PREEMPT Mon Apr 5 11:06:42 BST 2021`. That is a rebuild by
the Chi.Bio project, not BeagleBoard's package build; no dpkg package owns
its files. Its I2C driver was compared with BeagleBoard's tag in its binary
form (§0): it is the tag's source with two timeouts shortened.

Method: shallow fetch of `beagleboard/linux` tag `4.19.94-ti-r61` and stable
`v4.19.94`, plus Debian's last buster source (`linux_4.19.316-1`, from
archive.debian.org/debian-security; its `debian/patches` contain nothing for
i2c/omap/am335x). Diffs were taken on the build machine. The large trees are deleted.
Two small diffs were kept on the build machine (not in the repository):
`bb-r61-vs-v4.19.94-i2c-gpio-dts.diff` and
`v4.19.94-vs-debian-4.19.316-i2c.diff`. The device was not touched.

Overall, r61 changes 1484 files relative to v4.19.94 (+272k/−18k lines). Most of
it is TI SDK material (K3, DRA7, remoteproc/PRU, omapdrm, cpsw), BeagleBoard
DTs and overlays, aufs and wireguard.

## 0. The device's kernel vs the tagged sources

### What the Chi.Bio project says

- In the Chi.Bio forum
  ([thread, page 2](https://chi.bio/forums/topic/frequent-connection-errors-and-communication-failures/page/2/)),
  Harrison Steel wrote on 2021-04-05/06 that he built "a new Linux Kernel with
  changes in the hardware drivers" that cut "the 2 second timeout to be
  ~50ms". It shipped in `ChiBio-OS-2021-04-06.img.xz`. The legacy README says
  the same thing: "the operating system now includes adjustments to the base
  Linux Kernel". The source is not published, and no repository or tag holds it.
- The closest published source is BeagleBoard's tag `4.19.94-ti-r61` in
  `beagleboard/linux`. There, `OMAP_I2C_TIMEOUT` is still
  `msecs_to_jiffies(1000)`, the upstream value; so in Debian 4.19.316.

### What the binary shows (2026-12-18)

Method (on the build machine, `~/chibio-build/kernel-bin-compare/`, Docker
`debian:buster`, Debian's gcc-arm-linux-gnueabihf 8.3; the device was only read):
- The device's `/boot/vmlinuz-4.19.94-ti-r61` is the running kernel (same
  banner). It is an LZO zImage: the payload starts at byte 37832 (the
  `\x89LZO` at 34928 is a constant in the decompressor) and unpacks to a raw
  `Image`, loaded at 0xc0008000. `extract-vmlinux` does not work on it (it
  expects an ELF).
- i2c-omap is built in (`CONFIG_I2C_OMAP=y`). Its function addresses come from
  the device's `/proc/kallsyms`.
- The tag's `drivers/i2c/busses/i2c-omap.o` was built with the device's
  `/boot/config-4.19.94-ti-r61`. Both were disassembled and compared
  instruction by instruction, ignoring branch targets, relocated addresses
  (movw/movt) and literal pools.

Result: the same 22 functions with the same sizes and the same instructions,
except:

| Where | Tag r61 | Device | Meaning |
|---|---|---|---|
| `omap_i2c_wait_for_bb`, `omap_i2c_reset`, `omap_i2c_xfer_common` (3 places: bus-busy wait, start-condition wait, completion wait) | 250 jiffies | 8 jiffies | `OMAP_I2C_TIMEOUT` 1000 ms → 32 ms (HZ=250; probably written as `msecs_to_jiffies(30)`) |
| `omap_i2c_probe` | `mov r1, #1000` | `mov r1, #30` | `OMAP_I2C_PM_TIMEOUT`, the runtime-PM autosuspend delay: 1000 → 30 ms |
| strings | `Arbitration lost`, `controller timed out` | `Chi.Bio: Arbitration lost`, `Chi.Bio: controller timed out` | only these two messages carry the prefix |

- **So the device runs tag r61 with a small patch to i2c-omap:** both
  timeouts at about 30 ms, and two messages prefixed. The driver's logic,
  including its interrupt handling, is the tag's. "2 s → ~50 ms" in the forum
  matches: two 1 s waits (bus busy, then completion) became two 32 ms waits.
- The equivalent kernel can be rebuilt from the tag with a three-line patch
  (the two `#define`s, plus the messages if wanted).
- Only i2c-omap was compared. The rest of the kernel is assumed to be the tag
  with the device's config; that is not verified.
- Userspace cannot change these timeouts. The `I2C_TIMEOUT` ioctl only sets
  `adap->timeout`, which bounds the core's retries after arbitration loss, not
  the omap driver's waits.

## 1. What r61 changes against v4.19.94, for I2C

### drivers/i2c: the only changes are the atomic-transfer API (backport from 5.2/5.5)

- `include/linux/i2c.h`: adds `master_xfer_atomic` and `smbus_xfer_atomic` to
  `struct i2c_algorithm`.
- `drivers/i2c/i2c-core.h`, `i2c-core-base.c`, `i2c-core-smbus.c`: add
  `i2c_in_atomic_xfer_mode()`, which is `system_state > SYSTEM_RUNNING &&
  irqs_disabled()`, and `__i2c_lock_bus_helper()`. This is upstream 5.2
  `63b96983a5dd` "i2c: core: introduce callbacks for atomic transfers" and its
  series, including the use of the same locking for SMBus. It replaces the old
  `in_atomic() || irqs_disabled()` trylock in `i2c_transfer`.
- `i2c-mux.c`, `muxes/i2c-demux-pinctrl.c`, `algos/i2c-algo-bit.c` (+`can_do_atomic`),
  `busses/i2c-gpio.c`, `i2c-tegra-bpmp.c`, `i2c-stu300.c`: these pass the atomic
  hooks through or implement them. Same 5.2 series.
- `busses/i2c-omap.c`: adds a polling path. It splits
  `omap_i2c_isr_thread` into `omap_i2c_xfer_data()` and adds
  `omap_i2c_xfer_polling` as `.master_xfer_atomic`. This matches upstream
  5.5 "i2c: omap: Add the master_xfer_atomic hook" (Tero Kristo).

```
 static const struct i2c_algorithm omap_i2c_algo = {
-	.master_xfer	= omap_i2c_xfer,
+	.master_xfer	= omap_i2c_xfer_irq,
+	.master_xfer_atomic	= omap_i2c_xfer_polling,
```

- **Purpose:** I2C during very late shutdown/poweroff, with IRQs off (PMIC
  power-off). **It has no effect at run time:** the atomic path only runs when
  the system state is past RUNNING and IRQs are off. The normal interrupt path
  behaves the same as upstream.
- No changes in: `i2c-dev.c`, `muxes/i2c-mux-pca954x.c`, timeouts,
  `OMAP_I2C_PM_TIMEOUT`/autosuspend, recovery, or errata handling.

### Device tree (`arch/arm/boot/dts`; BeagleBoard-DeviceTrees e5947338 merged in)

- `am335x-bone-common.dtsi`: the `i2c2_pins` group is commented out and
  `&i2c2 { pinctrl-0 = <>; symlink = "bone/i2c/2"; clock-frequency = <100000>; }`.
- Pin setup for P9_19/P9_20 moves to `bone-pinmux-helper` nodes. Their
  "default" state is the same as upstream's:
  `AM33XX_IOPAD(0x097c, PIN_INPUT_PULLUP | MUX_MODE3)` (SCL) and `0x0978` (SDA).
  These nodes also offer gpio/can/spi/pru_uart/timer states for
  `config-pin`.
- `cape-universal` (`gpio-of-helper`) claims gpio0_12/13.
- **Electrically, i2c2 is the same as upstream:** mode 3, pull-up, 100 kHz.
  The cape EEPROM nodes at 0x54–0x57 exist in both.
- `am335x-boneblack-uboot-univ.dts` (what u-boot loads with
  `enable_uboot_cape_universal=1`) = `am33xx.dtsi` + `am335x-bone-common.dtsi`
  + `am335x-bone-common-univ.dtsi` + `bbb-bone-buses.dtsi`.
  - The univ dtsi gives every header pin a pinmux helper. For example P8_11
    (gpio1_13 = gpio45) defaults to `PIN_OUTPUT_PULLDOWN | INPUT_EN |
    MUX_MODE7`; P8_15 (gpio47) and P8_17 (gpio27) are the same.
  - `cape-universal` holds the GPIO lines.
- `am33xx.dtsi`: `aliases: aliases` label, `gpio-line-names`, PRUSS/rproc
  nodes, cpu `enable-method`.
  - The `i2c0/1/2` aliases are also in upstream, so `/dev/i2c-2` = i2c2 on
    both kernels.
- `arch/arm/boot/dts/Makefile`: `DTC_FLAGS += -@`. **All BB dtbs carry
  `__symbols__`, which u-boot overlays need.** Upstream/Debian 4.19 does not
  build with `-@`.

### Clock, hwmod, runtime PM

- Nothing that touches I2C.
- `omap_hwmod_33xx*`: adds `HWMOD_NEEDS_REIDLE` for cpgmac0, gpmc, tptc0-2 and
  usb_otg (TI suspend work).
- clk/ti, pm33xx, wkup_m3: TI suspend/DS0 and DRA7/K3 work.
- `gpio-omap.c`: one line, `bank->power_mode = 0` in resume-after-idle (TI PM).
- The i2c-omap runtime PM (`pm_runtime_use_autosuspend`, 1 s
  `OMAP_I2C_PM_TIMEOUT`) is identical to upstream. The crash noted in
  hal.md §7.6, where a late IRQ hits the idled controller, is not addressed in
  any of the three trees.

## 2. What upstream 4.19.y / Debian buster got later

| Change | r61 | v4.19.94 | Debian 4.19.316 |
|---|---|---|---|
| Atomic transfer API + i2c-omap polling hook | yes | no | **no** (feature, never in 4.19.y stable; not in debian/patches) |
| `c770657bd261` "i2c: omap: Fix standard mode false ACK readings" (`mask = IE & ~OMAP_I2C_STAT_NACK` in `omap_i2c_isr`) | **no** | no | **yes** |
| i2c-core: bus-recovery STOP timing (tsu:sto), `__i2c_transfer` checks `master_xfer`, `i2c_put_adapter` use-after-free, SMBus block-length check (`-EPROTO` if >32) | no | no | yes |
| i2c-dev: `cdev_device_add` lifetime fix, `kzalloc` in read, `nmsgs==0` → `-EINVAL` | no | no | yes |
| i2c-mux: class check ignores `I2C_CLASS_DEPRECATED` | no | no | yes |
| `omap_wdt` early_enable starts the watchdog | no | no | yes (irrelevant: the Chi.Bio watchdog is external, on P8_11) |
| `OMAP_I2C_TIMEOUT` (1000 → 32 ms) and `OMAP_I2C_PM_TIMEOUT` (1000 → 30 ms) shortened | no | no | no (only in the Chi.Bio build, §0) |
| `285df995f90e` "i2c: omap: fix IRQ storms" (2025; acks every enabled interrupt, drops the hard-IRQ filter) | no | no | no (after buster) |

- **The false-ACK fix matters for 100 kHz standard mode,** which is the
  Chi.Bio's speed. It was later found to cause NACK IRQ storms on another
  board. Upstream fixed that in `285df995f90e` "i2c: omap: fix IRQ storms"
  (2025, marked for stable). r61 lacks both, but has its own storm path (§5).
- **BB/TI-only (relevant):** the atomic-transfer machinery (not needed at run
  time), plus everything in §3.
- **Debian-only (relevant):** the false-ACK fix and the i2c-core/i2c-dev
  robustness fixes.

## 3. Other r61 items that matter to the Chi.Bio

### GPIO

- `gpio-omap` numbering is the same in all three trees: a static base per bank
  in probe order, so gpio45/47/27 = gpio1_13/gpio1_15/gpio0_27.
- r61 hacks `gpiolib.c` so that an already requested GPIO can be requested
  again. The `-EBUSY` branch is commented out. This lets sysfs export lines
  that `cape-universal` holds.
- `gpiolib-sysfs.c` adds a `label` attribute and read-only direction
  handling.
- `drivers/gpio/gpio-of-helper.c` and
  `drivers/misc/cape/beaglebone/bone-pinmux-helper.c` (the `config-pin` backend,
  used by Adafruit_BBIO in legacy) are BB-only.
- Debian: `CONFIG_GPIO_SYSFS=y`, so sysfs export works. Nothing claims the
  pins, so the hack is not needed.
- **But with an upstream dtb, nothing muxes P8_11/P8_15/P8_17 to mode 7.**
  These pads are gpmc_ad13/ad15/ad11. Whether their reset mux mode is GPIO or
  GPMC was not verified. If it is GPMC, the GPIO would toggle internally but not
  reach the pin. A small pinmux fragment (custom dtb or overlay) would be
  needed.

### PWM

The PCA9685 is driven from userspace over i2c-dev. r61 has
`CONFIG_PWM_PCA9685=y` and the TI ecap/ehrpwm drivers, plus a BB `pwm-pru.c`.
None of these is used; there is no PCA9685 DT node.

### TCA9548A

It is driven from userspace (writes to 0x74). The kernel `i2c-mux-pca954x` is
not bound and is identical in all trees.

### Overlays and cape manager

- 4.19 has no in-kernel capemgr. u-boot applies `uboot_overlay_*` and
  `enable_uboot_cape_universal` to the base dtb. This needs `__symbols__`
  (BB's `-@`).
- The overlays themselves (`/lib/firmware/*.dtbo`, for example
  `AM335X-PRU-RPROC-4-19-TI-00A0.dtbo`) come from the bb-cape-overlays /
  BeagleBoard-DeviceTrees package, not from this tree. That tree's
  `arch/arm/boot/dts/overlays/` has 63 sources, mostly BBAI and BONE-*.
- Debian: `# CONFIG_OF_OVERLAY is not set`, and its dtbs have no
  `__symbols__`. u-boot overlays on top of Debian's
  `am335x-boneblack.dtb` would fail unless the dtb is rebuilt with `-@`.

### PRU

- `pru_rproc.c`, `pruss.c` and `pruss_soc_bus.c` are TI-only in 4.19.
  Upstream got them in 5.9/5.10.
- The PRU rproc overlay targets nodes that only the TI tree has.
- The Chi.Bio does not use the PRU, so the overlay can be dropped.

### Config

The design relies on full PREEMPT, RT_GROUP_SCHED and HZ=250.

| Option | r61 `bb.org_defconfig` | Debian buster armmp |
|---|---|---|
| Preemption | `CONFIG_PREEMPT=y` | `CONFIG_PREEMPT_VOLUNTARY=y` (there is also `linux-image-rt-armmp`: `PREEMPT_RT_FULL`) |
| `CONFIG_RT_GROUP_SCHED` | `y` | **not set** |
| HZ | 250 | 250 |
| Other | `SCHED_AUTOGROUP=y` | `SCHED_AUTOGROUP=y` |
| `CONFIG_I2C_CHARDEV` | `y` | `m` |
| `CONFIG_I2C_OMAP` | `y` | `y` |
| `CONFIG_PINCTRL_SINGLE` | `y` | `y` |
| `CONFIG_ARM_TI_CPUFREQ` + `CPUFREQ_DT` | `y` | `ARM_TI_CPUFREQ` absent, `CPUFREQ_DT=m` (AM335x DVFS probably does not work, so the CPU stays at the boot clock; unverified) |

- Debian has no `RT_GROUP_SCHED`. That removes the systemd cpu-cgroup
  `rt_runtime_us` pitfall described in design.md. Real-time scheduling still
  works there, and only the global `sched_rt_runtime_us` limit applies.
- Debian's preemption model is weaker. Real-time latency gets worse, unless the
  rt flavour is used.

## 4. Conclusion: would Debian buster's stock armmp kernel work?

### Basically yes for I2C

- i2c-omap, i2c-dev and the i2c2 pinmux (upstream `am335x-boneblack.dtb`, mode 3,
  pull-up, 100 kHz) are all there, and `/dev/i2c-2` is the same bus.
- Debian even has one omap fix that r61 lacks, the standard-mode false-ACK fix
  (with the IRQ-storm caveat above), plus core/i2c-dev hardening.
- The only BB I2C delta, atomic transfers, does not matter at run time.

### What would be lost or need replacing

1. **The Chi.Bio 32 ms I2C timeout (and 30 ms autosuspend).** They are in
   neither BB's nor Debian's source. Stock Debian (like stock r61) waits about
   1 s, about 2 s on a stuck bus, per failure. Getting them back means
   rebuilding a kernel with the two-constant patch (§0).
2. **`CONFIG_PREEMPT` → `PREEMPT_VOLUNTARY`.** The timing assumptions of the
   real-time threads would need re-checking. Alternatives: the `rt-armmp`
   flavour, or a custom build.
3. **`RT_GROUP_SCHED` gone.** This is simpler for the units, but design.md's
   section on it would change.
4. **Header pin setup.** There is no cape-universal or `config-pin`, and no u-boot
   overlays on Debian dtbs (no `__symbols__`, no `OF_OVERLAY`). P8_11/15/17 need
   a mode-7 pinmux from a custom dtb or a dtb rebuilt with `-@` plus an overlay.
   The new HAL uses plain sysfs GPIO, so nothing else is needed.
5. **The PRU rproc overlay, TI suspend/DS0, SGX/omapdrm extras, `/dev/bone/*`
   symlinks and TI cpufreq (DVFS).** These are not needed by the Chi.Bio, except
   that DVFS/clock speed should be checked.
6. **Packaging.** Debian's kernel is generic, and BB's u-boot/uEnv flow expects
   `/boot/dtbs/<ver>/`. Booting a Debian kernel on the BB image needs
   `uname_r`/dtb paths set up by hand. This is untested.

### Bottom line

The I2C argument for staying on r61 is weak. **The real dependencies are:**

- the Chi.Bio-patched I2C timeout, which neither distribution source provides;
- full `CONFIG_PREEMPT`;
- the pinmux of the three GPIO pins.

A custom build from Debian's 4.19.316 (or a newer LTS) with `PREEMPT`, a pinmux
fragment and the timeout patch would cover these.

## 5. The IRQ storm of 2026-12-18

### What happened

Logs: dmesg and the journal, copied to the dev PC
(`~/.cache/chibio-incident-2026-12-18/`).
- An experiment ended at 10:35:21. Shortly before 10:43 a reactor's power
  supply was unplugged while the stack was running (the user's account; the
  logs cannot show it).
- 10:42:59: `omap_i2c 4819c000.i2c: Chi.Bio: Arbitration lost`, once. That is
  i2c2, the reactors' bus (`/dev/i2c-2`, irq 38).
- From then on irq 38 fired continuously: 406 million interrupts by 11:14
  (`/proc/interrupts`), on the order of 200 000 per second.
- Its kernel thread `irq/38-4819c000` runs SCHED_FIFO 50, above the HAL (40)
  and every other process. It took the CPU, up to the real-time limit
  (`sched_rt_runtime_us` 950 000 of 1 000 000). The HAL never ran again, so it
  stopped toggling the watchdog and the reactors lost power (the intended safe
  state). The other processes shared the remaining 5 %: the journal has no
  entry from 10:43 to 11:01, and ssh logins at 11:01 took tens of seconds.
- The storm did not end by itself. The device was rebooted at 11:17:51
  (`uptime -s`).
- Unrelated: `44e0b000.i2c` (i2c0, the HDMI chip `tda998x`) has timed out every
  12 s since at least 2026-12-16.

### Cause in the driver (r61 = the device's driver, §0)

- The hard handler `omap_i2c_isr` wakes the thread whenever
  `STAT & IE` is non-zero. The irq is level-triggered and `IRQF_ONESHOT`: it
  stays masked until the thread returns, then fires again at once if the
  condition still holds.
- The thread (`omap_i2c_isr_thread` → `omap_i2c_xfer_data`) masks `STAT` with
  `IE`, then drops XDR/XRDY while receiving, or RDR/RRDY while sending. If only
  such a bit is pending, it sees nothing to do, returns at once and **does
  not ack the bit**. Every other enabled bit (NACK, AL, ARDY, ROVR, XUDF,
  data) is acked.
- So a "transmit ready" bit left over while the controller is set up to
  receive (or the reverse) makes the hard handler and the thread call each other
  forever. An arbitration loss in the middle of a transfer, as here, can leave
  the controller like that: after AL the driver acks AL and the data bits it
  sees, does not reset the controller (by design since 2014, `b76911d2fe14`),
  and the core retries the transfer. **Which bit was stuck is not known;** this
  is the only path in the code that loops without doing anything.
- The driver would recover by itself: a transfer that gets no completion
  within `OMAP_I2C_TIMEOUT` (32 ms here) resets the controller
  (`omap_i2c_reset` + `__omap_i2c_init`), which clears all status bits. But
  that timeout runs in the thread that started the transfer, the HAL's, and the
  irq thread (FIFO 50) never lets it run (FIFO 40). The real-time limit only
  frees CPU for SCHED_OTHER tasks, not for lower real-time ones. Runtime PM,
  which disables the interrupts after 30 ms idle, never got there either: the
  HAL's transfer held the controller awake.

### What would need fixing in the driver

1. **Ack what is ignored.** In `omap_i2c_xfer_data`, ack the XDR/XRDY
   (receiving) or RDR/RRDY (sending) bits instead of only dropping them, or
   keep them out of `IE` while they don't apply. More generally, every bit
   that can make `omap_i2c_isr` return `IRQ_WAKE_THREAD` must be acked or
   handled by the thread. That is the idea of upstream's `285df995f90e`, which
   fixed the NACK variant of the same bug. It does not touch the
   receiver/transmitter filter: upstream's driver still drops those bits
   without acking them (checked 2026-12-18), so this needs its own patch.
2. **Optionally, bound the loop:** count consecutive thread runs without
   progress; past a limit, reset the controller (as the timeout path does) or
   disable the interrupt and fail the transfer with an error.
3. **Optionally, reset after arbitration loss** on this single-master bus, where
   AL can only mean a glitch on the lines (a powered-off or unplugged slave).

Any of these needs a rebuilt kernel (§0: tag r61 + the Chi.Bio constants +
the fix), so it belongs to the OS image work.

### Workarounds from userspace (not built or tested yet)

1. **Run the irq thread below the HAL.** For example, at start the supervisor
   (root) sets `irq/38-4819c000` to SCHED_FIFO 35 (`chrt -f -p 35 <pid>`; a
   runtime setting, no file changes; the kernel sets 50 again only if the
   driver is re-bound). In a storm the HAL then still runs: its transfer times
   out after 32 ms and the driver resets the controller, which should end the
   storm. Costs: the irq thread now waits while the HAL computes (the HAL
   mostly sleeps, and its transfers wait for that thread anyway), and
   processes between 35 and 40 would delay I2C; there are none today.
   Raising the HAL above 50 would do the same, but would also put it above the
   network and MMC irq threads.
2. **Reset the controller from userspace.** When the HAL sees the storm
   (irq 38's count in `/proc/interrupts` rising by more than, say, 10 000 per
   second) or repeated transfer errors, it closes `/dev/i2c-2` (i2c-dev holds
   the adapter, so an unbind would wait for it) and writes `4819c000.i2c` to
   `/sys/bus/platform/drivers/omap_i2c/unbind`, then `bind`. That resets and
   re-initialises the controller, after which the HAL reopens the bus. It
   needs 1 to run at all.
3. **Neither helps while the unplugged reactor holds the bus lines down.**
   Then the bus recovers only once it is fully disconnected. Until one of the
   above is built and tested by unplugging a reactor on purpose: stop the
   stack (or the reactor's own connection to the bus) before unplugging a
   reactor's power.
4. **What does not help:** the board's own watchdog (`RuntimeWatchdogSec` is 0;
   even if enabled, systemd still gets enough of the 5 % to feed it) and
   `I2C_TIMEOUT` (it does not reach the driver's waits, §0).

To find out which bit is stuck next time: read `I2C_IRQSTATUS_RAW`
(0x4819C024), `I2C_IRQSTATUS` (0x4819C028) and `I2C_IRQENABLE_SET`
(0x4819C02C) during the storm, e.g. with `devmem2` (not installed).
