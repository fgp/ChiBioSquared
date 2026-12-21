import sys, math, random
sys.path.insert(0, '/tmp/claude-1001/s/608787891672/scratchpad/proto')
from model import run, metrics, settle_time, train_metrics
from ctrls import LegacyPI, AdaptivePI, KalmanCtrl

H = 3600.0
def trains(on_min, off_min, rate, start):
    def f(t):
        if t < start: return 0.0
        k = (t - start) % ((on_min + off_min) * 60)
        return rate if k < on_min * 60 else 0.0
    return f

def turbido(start, seed=5):
    rng = random.Random(seed); segs = []; t = start
    while t < 30 * H:
        on = rng.uniform(5, 30) * 60; off = rng.uniform(5, 25) * 60; r = rng.uniform(0.5, 3.0)
        segs.append((t, t + on, r)); t += on + off
    def f(t):
        for a, b, r in segs:
            if a <= t < b: return r
        return 0.0
    return f

const = lambda v: (lambda t: v)
SC = {
 'cold start 25->37':   dict(duration=2*H, T0=25.0, target=const(37.0), rate=const(0.0)),
 'step 37->30->37':     dict(duration=6*H, T0=37.0, target=lambda t: 37.0 if t < 2*H or t >= 4*H else 30.0, rate=const(0.0), warm=True),
 'trains 1.6, k=1':     dict(duration=6*H, target=const(37.0), rate=trains(12, 12, 1.6, 1*H), kappa=1.0, Tm=29.0),
 'trains 6, k=0.26':    dict(duration=6*H, target=const(37.0), rate=trains(12, 12, 6.0, 1*H), kappa=0.26, Tm=29.0),  # nominal flow 4 ml/s, real 1.05
 'trains 0.4, k=4':     dict(duration=6*H, target=const(37.0), rate=trains(12, 12, 0.4, 1*H), kappa=4.0, Tm=29.0),
 'trains 1.6, Tm=18':   dict(duration=6*H, target=const(37.0), rate=trains(12, 12, 1.6, 1*H), kappa=1.0, Tm=18.0),
 'turbidostat random':  dict(duration=8*H, target=const(37.0), rate=turbido(1*H), kappa=0.5, Tm=29.0),
 'empty bottle':        dict(duration=8*H, target=const(37.0), rate=trains(12, 12, 1.6, 1*H), kappa=lambda t: 1.0 if t < 4*H else 0.0, Tm=29.0),
 'step during dosing':  dict(duration=6*H, target=lambda t: 37.0 if t < 3*H else 33.0, rate=trains(12, 12, 1.6, 1*H), kappa=1.0, Tm=29.0),
 'blind 30 min':        dict(duration=4*H, target=const(37.0), rate=const(0.0), fail=lambda t: 2*H <= t < 2.5*H),
}

# pump randomness for all dosing scenarios (per-dose scatter 15 %, drift 25 % over ~2 h)
for _k, _v in SC.items():
    if _k.startswith(('trains', 'turbid', 'empty', 'step during')):
        _v.setdefault('jitter', 0.15); _v.setdefault('drift', 0.25)

def evaluate(ctrls, seeds=(1, 2, 3), only=None, verbose=True):
    res = {}
    for name, sc in SC.items():
        if only and name not in only: continue
        for c in ctrls:
            ms = []
            for sd in seeds:
                out = run(c, sc, seed=sd)
                t0 = 1*H if name.startswith(('trains', 'turbid', 'empty', 'step during')) else 0.0
                if name.startswith('blind'): t0 = 1.5*H
                m = metrics(out, t0)
                if name.startswith('cold'): m['settle'] = settle_time(out, 0.0)
                if name.startswith('step 37'):
                    m['settle'] = (settle_time(out, 2*H), settle_time(out, 4*H))
                    m.update(metrics(out, 2*H))
                if name.startswith(('trains', 'empty')):
                    tm = train_metrics(run.mins, sc['rate'], 1*H, 24*60)
                    m['first'] = tm[0]; m['later'] = (min(a for a, b in tm[2:]), max(b for a, b in tm[2:]))
                    if name.startswith('empty'): m['after_empty'] = max(b for a, b in tm[6:])
                ms.append(m)
            agg = {k: (round(sum(m[k] for m in ms)/len(ms),3) if not isinstance(ms[0][k], tuple) else tuple(round(sum(m[k][i] for m in ms)/len(ms),2) for i in range(2))) for k in ms[0]}
            res[(name, c.name)] = agg
            if verbose:
                print(f"{name:22s} {c.name:28s} " + ' '.join(f"{k}={v if isinstance(v, tuple) else round(v, 3)}" for k, v in agg.items()))
    return res

if __name__ == '__main__':
    evaluate([LegacyPI(), AdaptivePI(), KalmanCtrl()])
