import sys,os; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from replay import *
def duty_noise(rows):
    us=[r[3] for r in rows]; w=300; out=[]
    for i in range(w, len(us)-w, 10):
        m=sum(us[i-w:i+w:10])/len(us[i-w:i+w:10]); out.append((us[i]-m)**2)
    return (sum(out)/len(out))**.5
VARIANTS=[
 ('current (legacy gains, band)', lambda u0: Legacy(I0=u0)),
 ('re-tune + anti-windup, no FF', lambda u0: Proposed(I0=u0, ff=False)),
 ('legacy gains + learned FF', lambda u0: Proposed(I0=u0, kp=0.25, ki=0.0005, period=30)),
 ('proposed: re-tune + learned FF', lambda u0: Proposed(I0=u0)),
 ('proposed, G already learned', lambda u0: Proposed(I0=u0, G0=0.21)),
]
def evaluate(dev,t0,u0,mk,seeds=(1,2,3),**kw):
    res=[]
    for s in seeds:
        c=mk(u0); rows=run(dev,c,t0,29820,u0=u0,seed=s,**kw)
        Ts=[r[1]-37 for r in rows if r[0]>=t0+600]
        res.append((min(Ts),max(Ts),(sum(x*x for x in Ts)/len(Ts))**.5,duty_noise(rows),max(r[3] for r in rows)))
    return [sum(x[i] for x in res)/len(res) for i in range(5)]
