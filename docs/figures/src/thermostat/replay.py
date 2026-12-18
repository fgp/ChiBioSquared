import sys,os; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from series import d, names, doses, window, mean
from model import *
def dose_list(dev):
    # (t, ml delivered, pump-1 on-time in s per minute)
    return [(t, ml, on) for t,rate,on,ml in doses(dev)]
def observed(dev, t0, t1, step=60):
    ir=d[dev]['hw.temp.ir']; du=d[dev]['hw.heater.duty']
    return [(a, mean(window(ir,a,a+step)), mean(window(du,a,a+step))) for a in range(int(t0),int(t1),step)]
def bins(rows, t0, t1, step=60):
    out=[]
    for a in range(int(t0),int(t1),step):
        seg=[r for r in rows if a<=r[0]<a+step]
        irs=[r[2] for r in seg if r[2] is not None]
        out.append((a, mean([r[1] for r in seg]), mean(irs) if irs else float('nan'), mean([r[3] for r in seg])))
    return out
def run(dev, ctrl, t0, t1, u0=0.19, seed=1, noise=0.15, **pk):
    p=Plant(37.0, t_amb_for(u0), h0=u0, **pk)
    return simulate(ctrl, p, t0, t1, doses=[x for x in dose_list(dev) if t0<=x[0]<t1], noise=noise, seed=seed)
