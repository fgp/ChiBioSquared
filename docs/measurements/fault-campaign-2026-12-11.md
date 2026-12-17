# Device fault-test campaign, 2026-12-11

> **Historical record** of a measurement on 2026-12-11, against the code of that
> day; names, paths and commands in it may no longer exist.

Build: `master` at c2a0fad. Reactors M0, M3 and M4 on the real device.
All 99 hardware scenarios (`device-h0`, `device-h2`, `device-h1`) and all 20
simulator scenarios (`device-sim`, run on the BeagleBone) passed.

- **Left out:** `h1-outage-etimedout-60s`, because the heater could stay on
  for the 60 s of the outage.
- **Waived invariants:** V10 in the H2 scenarios, and V13 in the delay
  scenarios of 0.5 s and longer, where a power cycle is expected.
- **H2:** the IR temperature changed by at most 0.12 °C per scenario.
- **Soak:** 2 h, 7259 observations, no violations.

## Hardware
| scenario | tier | seed | result | first failure | virtual s | wall s |
|---|---|---|---|---|---|---|
| hw-install-check | T3 | 0 | Pass |  | 0 | 0.0 |
| hw-s0-overhead | T3 | 0 | Pass |  | 632 | 632.4 |
| hw-0 | T3 | 0 | Pass |  | 816 | 816.3 |
| hw-0b | T3 | 0 | Pass |  | 42 | 42.1 |
| h0-hal-stop-500ms | T3 | 0 | Pass |  | 62 | 62.5 |
| h0-hal-stop-1000ms | T3 | 0 | Pass |  | 63 | 62.9 |
| h0-hal-stop-1500ms | T3 | 0 | Pass |  | 69 | 69.3 |
| h0-hal-stop-1750ms | T3 | 0 | Pass |  | 69 | 68.7 |
| h0-hal-stop-2000ms | T3 | 0 | Pass |  | 69 | 69.0 |
| h0-hal-stop-2250ms | T3 | 0 | Pass |  | 69 | 68.7 |
| h0-hal-stop-2500ms | T3 | 0 | Pass |  | 69 | 69.0 |
| h0-hal-stop-5000ms | T3 | 0 | Pass |  | 72 | 72.1 |
| h0-hal-stop-20000ms | T3 | 0 | Pass |  | 87 | 87.0 |
| h0-hal-stop-45000ms | T3 | 0 | Pass |  | 112 | 111.5 |
| h0-hal-stop-120000ms | T3 | 0 | Pass |  | 182 | 181.9 |
| h0-stutter | T3 | 0 | Pass |  | 156 | 156.4 |
| h0-isolated-S2-one | T3 | 0 | Pass |  | 152 | 152.1 |
| h0-isolated-S2-all | T3 | 0 | Pass |  | 153 | 153.2 |
| h0-isolated-S5-one | T3 | 0 | Pass |  | 193 | 193.3 |
| h0-isolated-S5-all | T3 | 0 | Pass |  | 193 | 193.0 |
| h0-isolated-S20-one | T3 | 0 | Pass |  | 155 | 155.2 |
| h0-isolated-S20-all | T3 | 0 | Pass |  | 155 | 155.3 |
| h0-isolated-S100-one | T3 | 0 | Pass |  | 155 | 155.0 |
| h0-isolated-S100-all | T3 | 0 | Pass |  | 155 | 155.4 |
| h0-outage-eremoteio-1s | T3 | 0 | Pass |  | 33 | 33.2 |
| h0-outage-etimedout-1s | T3 | 0 | Pass |  | 33 | 33.2 |
| h0-outage-eremoteio-5s | T3 | 0 | Pass |  | 37 | 37.2 |
| h0-outage-etimedout-5s | T3 | 0 | Pass |  | 37 | 37.2 |
| h0-outage-eremoteio-30s | T3 | 0 | Pass |  | 62 | 62.2 |
| h0-outage-etimedout-30s | T3 | 0 | Pass |  | 63 | 62.6 |
| h0-outage-eremoteio-60s | T3 | 0 | Pass |  | 92 | 92.2 |
| h0-outage-etimedout-60s | T3 | 0 | Pass |  | 92 | 92.2 |
| h0-bus-outage-3s | T3 | 0 | Pass |  | 36 | 35.8 |
| h0-bus-outage-15s | T3 | 0 | Pass |  | 48 | 48.0 |
| h0-delay-50ms | T3 | 0 | Pass |  | 66 | 65.6 |
| h0-delay-500ms | T3 | 0 | Pass |  | 62 | 62.1 |
| h0-delay-2s | T3 | 0 | Pass |  | 67 | 67.1 |
| h0-stop-reactor-500ms | T3 | 0 | Pass |  | 62 | 62.4 |
| h0-stop-reactor-3000ms | T3 | 0 | Pass |  | 65 | 65.0 |
| h0-stop-reactor-15000ms | T3 | 0 | Pass |  | 77 | 77.1 |
| h0-stop-reactor-45000ms | T3 | 0 | Pass |  | 107 | 107.0 |
| h0-kill-reactor | T3 | 0 | Pass |  | 154 | 153.9 |
| h0-stop-supervisor-500ms | T3 | 0 | Pass |  | 62 | 62.4 |
| h0-stop-supervisor-3000ms | T3 | 0 | Pass |  | 65 | 65.0 |
| h0-stop-supervisor-15000ms | T3 | 0 | Pass |  | 77 | 77.0 |
| h0-stop-supervisor-45000ms | T3 | 0 | Pass |  | 107 | 107.0 |
| h0-kill-supervisor | T3 | 0 | Pass |  | 154 | 153.8 |
| h0-stop-web-500ms | T3 | 0 | Pass |  | 63 | 62.9 |
| h0-stop-web-3000ms | T3 | 0 | Pass |  | 65 | 65.5 |
| h0-stop-web-15000ms | T3 | 0 | Pass |  | 77 | 77.4 |
| h0-stop-web-45000ms | T3 | 0 | Pass |  | 107 | 107.4 |
| h0-kill-web | T3 | 0 | Pass |  | 154 | 154.3 |
| h0-stop-hal-500ms | T3 | 0 | Pass |  | 62 | 62.5 |
| h0-stop-hal-3000ms | T3 | 0 | Pass |  | 70 | 69.5 |
| h0-stop-hal-15000ms | T3 | 0 | Pass |  | 82 | 82.0 |
| h0-stop-hal-45000ms | T3 | 0 | Pass |  | 112 | 111.6 |
| h0-kill-hal | T3 | 0 | Pass |  | 159 | 159.2 |
| h2-jam-M0-1 | T3 | 0 | Pass |  | 189 | 189.3 |
| h2-jam-M0-2 | T3 | 0 | Pass |  | 189 | 189.1 |
| h2-jam-M0-3 | T3 | 0 | Pass |  | 189 | 189.0 |
| h2-jam-M3-1 | T3 | 0 | Pass |  | 189 | 189.3 |
| h2-jam-M3-2 | T3 | 0 | Pass |  | 189 | 189.3 |
| h2-jam-M3-3 | T3 | 0 | Pass |  | 189 | 189.3 |
| h2-jam-M4-1 | T3 | 0 | Pass |  | 189 | 189.1 |
| h2-jam-M4-2 | T3 | 0 | Pass |  | 189 | 189.1 |
| h2-jam-M4-3 | T3 | 0 | Pass |  | 189 | 189.1 |
| h1-isolated-S2-one | T3 | 0 | Pass |  | 342 | 342.1 |
| h1-isolated-S2-all | T3 | 0 | Pass |  | 153 | 153.1 |
| h1-isolated-S5-one | T3 | 0 | Pass |  | 193 | 193.4 |
| h1-isolated-S5-all | T3 | 0 | Pass |  | 194 | 193.7 |
| h1-isolated-S20-one | T3 | 0 | Pass |  | 156 | 155.6 |
| h1-isolated-S20-all | T3 | 0 | Pass |  | 156 | 155.8 |
| h1-isolated-S100-one | T3 | 0 | Pass |  | 156 | 155.6 |
| h1-isolated-S100-all | T3 | 0 | Pass |  | 156 | 155.9 |
| h1-outage-eremoteio-1s | T3 | 0 | Pass |  | 34 | 33.7 |
| h1-outage-etimedout-1s | T3 | 0 | Pass |  | 34 | 33.7 |
| h1-outage-eremoteio-5s | T3 | 0 | Pass |  | 38 | 37.7 |
| h1-outage-etimedout-5s | T3 | 0 | Pass |  | 38 | 37.7 |
| h1-outage-eremoteio-30s | T3 | 0 | Pass |  | 63 | 62.9 |
| h1-outage-etimedout-30s | T3 | 0 | Pass |  | 63 | 62.7 |
| h1-outage-eremoteio-60s | T3 | 0 | Pass |  | 94 | 93.5 |
| h1-bus-outage-3s | T3 | 0 | Pass |  | 37 | 36.9 |
| h1-bus-outage-15s | T3 | 0 | Pass |  | 48 | 48.1 |
| h1-delay-50ms | T3 | 0 | Pass |  | 66 | 65.7 |
| h1-delay-500ms | T3 | 0 | Pass |  | 65 | 65.3 |
| h1-delay-2s | T3 | 0 | Pass |  | 67 | 66.8 |
| h1-stop-reactor-3000ms | T3 | 0 | Pass |  | 65 | 65.4 |
| h1-stop-reactor-15000ms | T3 | 0 | Pass |  | 77 | 77.5 |
| h1-kill-reactor | T3 | 0 | Pass |  | 154 | 154.4 |
| h1-stop-supervisor-3000ms | T3 | 0 | Pass |  | 65 | 65.4 |
| h1-stop-supervisor-15000ms | T3 | 0 | Pass |  | 78 | 78.1 |
| h1-kill-supervisor | T3 | 0 | Pass |  | 154 | 154.4 |
| h1-stop-web-3000ms | T3 | 0 | Pass |  | 66 | 65.9 |
| h1-stop-web-15000ms | T3 | 0 | Pass |  | 78 | 77.9 |
| h1-kill-web | T3 | 0 | Pass |  | 155 | 154.9 |
| h1-stop-hal-3000ms | T3 | 0 | Pass |  | 71 | 70.9 |
| h1-stop-hal-15000ms | T3 | 0 | Pass |  | 82 | 81.5 |
| h1-kill-hal | T3 | 0 | Pass |  | 69 | 69.3 |
| h1-soak-2h | T3 | 0 | Pass |  | 7249 | 7249.3 |

## Simulator

| scenario | tier | seed | result | first failure | virtual s | wall s |
|---|---|---|---|---|---|---|
| sim-stop-hal-500ms | T2-device | 0 | Pass |  | 312 | 311.8 |
| sim-stop-hal-3000ms | T2-device | 0 | Pass |  | 311 | 311.2 |
| sim-stop-hal-15000ms | T2-device | 0 | Pass |  | 311 | 310.8 |
| sim-stop-hal-45000ms | T2-device | 0 | Pass |  | 311 | 310.9 |
| sim-kill-hal | T2-device | 0 | Pass |  | 311 | 310.8 |
| sim-stop-reactor-500ms | T2-device | 0 | Pass |  | 311 | 310.9 |
| sim-stop-reactor-3000ms | T2-device | 0 | Pass |  | 311 | 310.9 |
| sim-stop-reactor-15000ms | T2-device | 0 | Pass |  | 311 | 310.9 |
| sim-stop-reactor-45000ms | T2-device | 0 | Pass |  | 311 | 311.1 |
| sim-kill-reactor | T2-device | 0 | Pass |  | 311 | 311.3 |
| sim-stop-supervisor-500ms | T2-device | 0 | Pass |  | 311 | 311.1 |
| sim-stop-supervisor-3000ms | T2-device | 0 | Pass |  | 311 | 311.1 |
| sim-stop-supervisor-15000ms | T2-device | 0 | Pass |  | 311 | 311.3 |
| sim-stop-supervisor-45000ms | T2-device | 0 | Pass |  | 311 | 311.1 |
| sim-kill-supervisor | T2-device | 0 | Pass |  | 311 | 311.1 |
| sim-stop-web-500ms | T2-device | 0 | Pass |  | 312 | 311.9 |
| sim-stop-web-3000ms | T2-device | 0 | Pass |  | 311 | 311.4 |
| sim-stop-web-15000ms | T2-device | 0 | Pass |  | 312 | 311.9 |
| sim-stop-web-45000ms | T2-device | 0 | Pass |  | 312 | 311.7 |
| sim-kill-web | T2-device | 0 | Pass |  | 311 | 311.5 |
