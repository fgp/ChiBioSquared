Python prototypes behind report.tex (plain Python 3, no dependencies).

- `model.py`: plant (vial, heater lag, medium mixing, pump scatter and drift), runner, metrics.
- `ctrls.py`: legacy PI, PI with learned medium gain, KF and EKF with fixed lag.
- `ekf6.py`: the chosen design (EKF on T, h, d, g, eta, log lag), as in scripts/std/thermostat.rhai.
- `scen.py`, `sweep.py`, `robust.py`: scenarios, tuning sweeps, randomized-plant comparison.
- `margin.py`, `margins_table.py`: linearized loop and the margin table.

Run from this directory, e.g. `python3 margins_table.py`. The report's comparison table:
`python3 -c "from robust import robust; ..."` as in report section 5.1 (controllers built with
k=0.5, qg=1e-5, qd=1e-7, qe=1e-8).
