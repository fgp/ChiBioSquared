"""Prints the numbers of docs/thermostat.md, section 5 (simulated replay of the recorded doses)."""
import sys,os; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from variants import *
def ev(dev,t0,u0,mk,seeds=(1,2,3),**kw):
    acc=[]
    for s in seeds:
        rows=run(dev,mk(u0),t0,29820,u0=u0,seed=s,**kw)
        rr=[r for r in rows if r[0]>=t0+600]
        Ts=[r[1]-37 for r in rr]
        m60=[sum(r[1] for r in rr[i:i+60])/60-37 for i in range(0,len(rr)-60,60)]
        acc.append(((sum(x*x for x in Ts)/len(Ts))**.5,min(m60),max(m60),min(Ts),max(Ts),duty_noise(rows)))
    return [sum(a[i] for a in acc)/len(acc) for i in range(6)]
if __name__=='__main__':
    for dev,t0,u0 in ((1,15000,0.19),(2,23000,0.17)):
        print(names[dev])
        for lab,mk in VARIANTS:
            print('| %s | %.2f | %+.2f / %+.2f | %+.2f / %+.2f | %.3f |'%(lab,*ev(dev,t0,u0,mk)))
    print('robustness, M0: today rms, 60-s extremes | proposed rms, 60-s extremes')
    for lab,kw in (('heater lag 60 s',dict(tau_h=60.0)),('heater gain 0.029',dict(a=0.029)),('inflow 1.5x',dict(b_ratio=0.3)),('IR noise 0.25',dict(noise=0.25))):
        a=ev(1,15000,0.19,VARIANTS[0][1],**kw); b=ev(1,15000,0.19,VARIANTS[3][1],**kw)
        print('| %s | %.2f | %+.2f / %+.2f | %.2f | %+.2f / %+.2f |'%(lab,a[0],a[1],a[2],b[0],b[1],b[2]))
    # IR noise per reactor: sd of single readings from differences of consecutive 10-s readings, undosed period
    print('IR noise (9000-16000 s, no doses): robust sd (median abs diff), plain sd, share of >0.6 C steps')
    for dev in (1,2,3,4):
        ir=d[dev]['hw.temp.ir']
        diffs=[b[1]-a[1] for a,b in zip(ir,ir[1:]) if 8<=b[0]-a[0]<=12 and 9000<a[0]<16000]
        ad=sorted(abs(x) for x in diffs)
        print('  %s  %.3f  %.3f  %.1f%%'%(names[dev],ad[len(ad)//2]*1.4826/2**.5,(sum(x*x for x in diffs)/len(diffs))**.5/2**.5,100*sum(1 for x in diffs if abs(x)>0.6)/len(diffs)))
    # phase margin of the continuous loop PI * a/s * 1/(1+tau_h s) * exp(-theta s)
    import cmath, math
    def pm(kp,ki=0.001,a=0.035,tauh=30,theta=10):
        L=lambda w: (kp+ki/(1j*w))*a/(1j*w)/(1+1j*w*tauh)*cmath.exp(-1j*w*theta)
        lo,hi=1e-4,1.0
        for _ in range(200):
            m=(lo*hi)**.5
            if abs(L(m))>1: lo=m
            else: hi=m
        ph=math.degrees(cmath.phase(L(lo)))
        return 180+ph if ph<0 else ph-180
    print('phase margin (deg), I 0.001/s')
    for theta in (10,20):
        for tauh in (30,60):
            print('  dead time %d s, heater lag %d s:'%(theta,tauh),' '.join('P %.2f: %.0f'%(k,pm(k,tauh=tauh,theta=theta)) for k in (0.25,0.5,0.75,1.0,1.5)))
