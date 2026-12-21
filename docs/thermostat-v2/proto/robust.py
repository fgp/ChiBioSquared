import sys, random; sys.path.insert(0,'.')
from scen import *
from ctrls import EKFCtrl
from ekf6 import EKF6

def rand_plant(seed):
    r = random.Random(1000 + seed)
    return dict(tau_h=r.uniform(10, 90), K=r.uniform(60, 80), tau=r.uniform(1900, 2500), Ta=r.uniform(21, 28))

def lag_step(t):  # not used directly
    pass

def robust(cs, seeds=range(1, 9)):
    for nm in ['cold start 25->37', 'step 37->30->37', 'turbidostat random', 'trains 1.6, k=1']:
        for c in cs:
            ms = []
            for sd in seeds:
                sc = dict(SC[nm]); sc['plant'] = rand_plant(sd)
                out = run(c, sc, seed=sd)
                if nm.startswith('cold'):
                    m = {'settle': settle_time(out, 0.0), 'over': max(o[1]-37 for o in out)}
                elif nm.startswith('step'):
                    m = {'up': settle_time(out, 4*H), 'over_up': max(o[1]-o[4] for o in out if o[0] > 4*H)}
                else:
                    mm_ = metrics(out, 1*H); m = {'mdip': mm_['mdip'], 'mover': mm_['mover'], 'rms': mm_['rms']}
                ms.append(m)
            agg = {k: f"{sum(m[k] for m in ms)/len(ms):.3g} (worst {max(m[k] for m in ms) if k not in ('mdip',) else min(m[k] for m in ms):.3g})" for k in ms[0]}
            print(f"{nm[:18]:18s} {c.name:22s} {agg}")

if __name__ == '__main__':
    from ctrls import LegacyPI, AdaptivePI
    robust([LegacyPI(), AdaptivePI(seed_target=False, name='PI + learned gain'),
            EKFCtrl(k=0.5, qg=1e-5, qd=1e-7, qe=1e-8, name='EKF5 (tau 30 fixed)'),
            EKF6(k=0.5, name='EKF6 (tau learned)'), EKF6(k=0.5, est_eta=False, name='EKF6 no eta')])
