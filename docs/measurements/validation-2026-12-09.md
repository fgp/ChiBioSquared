# Heater regulation on the device (2026-12-09)

The measurement the heater rule of the deploy-and-run-on-device skill rests
on ("regulation is proven"). Device: BeagleBone Black, reactors M0
`49163623021729157794` and M2 `12296622731729157794`.

## 1. Soak: standard runs on M0 and M2 (2026-12-09, 6.7 h)

Both reactors ran the standard `thermostat` at 30 °C with stirring 0.5 and
no pumping, under the HAL's test safety profile (35 °C cap, 36 °C
cut-off). An independent monitor (15 s period) would have stopped the
stack at IR > 33 °C or on missing or implausible IR readings; it never
triggered.

**Regulation:** IR settled at 29.7–30.2 °C on both reactors with heater duty
≈ 0.01–0.08 (ambient ≈ 25–29 °C). The bus stayed `ok` throughout: no mux
resets, transient errors or failed bursts.

A cold start to 35 °C on the same reactors is in
[thermostat-convergence-2026-12-10.md](thermostat-convergence-2026-12-10.md).
