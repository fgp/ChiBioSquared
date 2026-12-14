"""Summarise the stirring monitor per reactor from an experiment database.
Usage: monstats.py experiment.sqlite [t_from] [t_to]"""
import sqlite3,sys,statistics as st
db=sys.argv[1]; t0=float(sys.argv[2]) if len(sys.argv)>2 else 0; t1=float(sys.argv[3]) if len(sys.argv)>3 else 1e12
c=sqlite3.connect(f'file:{db}?mode=ro',uri=True)
var={n:v for v,n in c.execute("select var,name from variables")}
def series(dev,name):
    if name not in var: return []
    return [x for x in c.execute("select r.t_exp, s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq where s.dev=? and s.var=? order by r.seq",(dev,var[name])).fetchall() if t0<=x[0]<=t1]
slots={'63513592342893957734':'M0','12296622731729157794':'M3','49163623021729157794':'M4','51211625181728357670':'M7'}
for dev,did in sorted(c.execute("select dev,device_id from devices").fetchall(),key=lambda x:slots.get(x[1],x[1])):
    why=series(dev,'stirring_monitor.pulses'); secs=dict(series(dev,'stirring_monitor.pulses_s'))
    st_=series(dev,'stirring_monitor.status'); p=series(dev,'stirring_monitor.stirring_stuck')
    lv=series(dev,'hw.stir.level')
    if not lv: continue
    span=(min(lv[-1][0],t1)-max(lv[0][0],t0))/3600
    armed=series(dev,'stirring_monitor.armed')
    t_arm=next((t for t,v in armed if v>0), 1e12)
    wig=[secs.get(t,0) for t,w in why if w=='wiggle' and t>=t_arm]; warm=[t for t,w in why if w=='wiggle' and t<t_arm]
    fr=[t for t,w in why if w=='free']
    # stuck-mode episodes: free rounds less than 90 s apart
    eps=[]
    for t in fr:
        if eps and t-eps[-1][1]<90: eps[-1]=(eps[-1][0],t,eps[-1][2]+1)
        else: eps.append((t,t,1))
    span=(min(lv[-1][0],t1)-max(t_arm,t0))/3600 if t_arm<1e12 else 0
    watch=[t for t,s in st_ if s=='watching']
    print(f"{slots.get(did,did)}: {span:.2f} h watched, wiggles {len(wig)} ({sum(wig):.0f} s, {len(wig)/max(span,1e-9):.1f}/h, {sum(wig)/max(span,1e-9):.0f} s/h)"
          + (f", effort median {st.median(wig):.1f} s, max {max(wig):.1f} s, ≥5 s: {sum(1 for w in wig if w>=5)}" if wig else "")
          + f"; warm-up wiggles {len(warm)}; stuck mode {len(eps)}×" + (f" {[(round(a), round(b-a), r) for a,b,r in eps]} (start s, last round after s, rounds)" if eps else "")
          + (f"; max belief {max(v for _,v in p):.3f}" if p else ""))
