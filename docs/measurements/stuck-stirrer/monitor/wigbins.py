"""Per pulse train: on-time and whether the phase right after it showed a vortex.
Usage: wigbins.py db..."""
import sqlite3,sys,math
from collections import defaultdict
slots={'63513592342893957734':'M0','12296622731729157794':'M3','49163623021729157794':'M4','51211625181728357670':'M7'}
bins=[0.02,0.05,0.1,0.2,0.5,1.0,2.01]
def b(x):
    for i in range(len(bins)-1):
        if bins[i]<=x<bins[i+1]: return i
    return len(bins)-2
res=defaultdict(lambda: defaultdict(lambda:[0,0]))   # kind -> bin -> [tries, released]
whole=defaultdict(lambda:[0,0])
for db in sys.argv[1:]:
    c=sqlite3.connect(f'file:{db}?mode=ro',uri=True)
    var={n:v for v,n in c.execute("select var,name from variables")}
    if 'stirring_monitor.pulses_on' not in var: continue
    for dev,did in c.execute("select dev,device_id from devices").fetchall():
        def ser(name):
            if name not in var: return []
            return c.execute("select r.t_exp,s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq where s.dev=? and s.var=? order by r.seq",(dev,var[name])).fetchall()
        # text values may live elsewhere; try both value columns
        def sert(name):
            if name not in var: return []
            cols=[r[1] for r in c.execute("pragma table_info(sample_values)")]
            col='text' if 'text' in cols else 'value'
            return c.execute(f"select r.t_exp,s.{col} from sample_values s join records r on r.dev=s.dev and r.seq=s.seq where s.dev=? and s.var=? order by r.seq",(dev,var[name])).fetchall()
        why=dict(sert('stirring_monitor.pulses')); ons=sert('stirring_monitor.pulses_on')
        ev=ser('stirring_monitor.evidence')
        for t,s in ons:
            kind=why.get(t,'?')
            if kind not in ('wiggle','free'): continue
            nxt=next((v for te,v in ev if te>t),None)
            if nxt is None: continue
            rel=nxt<0
            ds=[float(x) for x in str(s).split()]
            key=(slots.get(did,did),kind)
            for d in ds:
                r=res[key][b(d)]; r[0]+=1; r[1]+=rel
            w=whole[(key, 'max<=0.1' if max(ds)<0.1 else ('max<0.5' if max(ds)<0.5 else 'max>=0.5'))]; w[0]+=1; w[1]+=rel
for key in sorted(res):
    print(key, '  '.join(f"{bins[i]:.2f}-{bins[i+1]:.2f}: {v[1]}/{v[0]}" for i,v in sorted(res[key].items())))
print()
for key in sorted(whole): print(key, whole[key])
