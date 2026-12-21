import sys; sys.path.insert(0,'.')
from scen import *
variants = {'nominal': {}, 'K=55': dict(plant=dict(K=55.0)), 'K=85': dict(plant=dict(K=85.0)),
 'tau=1600': dict(plant=dict(tau=1600.0)), 'tau_h=60': dict(plant=dict(tau_h=60.0)), 'noisy': dict(sigma=0.2, spike_p=0.05)}
def sweep(cs, scen_names=('turbidostat random', 'cold start 25->37', 'step 37->30->37')):
    for vn, v in variants.items():
        for nm in scen_names:
            sc = dict(SC[nm]); sc.update(v)
            for c in cs:
                ms=[]
                for sd in (1,2,3):
                    out = run(c, sc, seed=sd)
                    if nm.startswith('turb'):
                        m = metrics(out, 1*H); m = {k: m[k] for k in ('mdip','mover','rms','dutysd')}
                    elif nm.startswith('cold'):
                        m = {'settle': settle_time(out,0.0), 'over': metrics(out,0)['mover'], 'dutysd': metrics(out,1*H)['dutysd']}
                    else:
                        m = {'down': settle_time(out,2*H), 'up': settle_time(out,4*H), 'over_up': max(o[1]-o[4] for o in out if o[0]>4*H)}
                    ms.append(m)
                print(f"{vn:9s} {nm[:8]:8s} {c.name:18s}", {k: round(sum(m[k] for m in ms)/3,3) for k in ms[0]})
if __name__ == '__main__':
    qs = [float(x) for x in sys.argv[1:]]
    sweep([KalmanCtrl(k=0.5, qg=1e-6, qd=q, name=f'KF qd={q}') for q in qs])
