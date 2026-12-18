"""The recorded data of experiment 2026-12-18T05-55-18 (copy of its experiment.sqlite).

Set THERMO_DB to the path of the copy (the database is not in the repository)."""
import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from load import load
d, names = load(os.environ['THERMO_DB'])
FLOWCH = [(19843, 1.7), (21138, 1.0)]   # chemostat.flow changes (experiment time, ml/s), from 4.0
ACT = 1.05                              # ml/s that pump 1 on M0 actually moves (docs/measurements/flowrate)
def flow(t):
    f = 4.0
    for tt, v in FLOWCH:
        if t >= tt: f = v
    return f
def doses(dev):
    """(t, commanded ml, pump-1 run time s, delivered ml) for every cycle that pumped medium."""
    out = []
    for t, v in d[dev]['chemostat.pump1_rate']:
        if v > 0:
            on = v / flow(t)
            out.append((t, v, on, on * ACT))
    return out
def window(series, a, b):
    return [v for t, v in series if a <= t < b]
def mean(x):
    return sum(x) / len(x) if x else float('nan')
