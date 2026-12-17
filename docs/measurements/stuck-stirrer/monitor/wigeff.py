import sqlite3,sys
from collections import defaultdict
out=defaultdict(lambda:[0,0])
for db in sys.argv[1:]:
    c=sqlite3.connect(f'file:{db}?mode=ro',uri=True)
    var={n:v for v,n in c.execute("select var,name from variables")}
    if 'stirring_monitor.pulses_on' not in var: continue
    cols=[r[1] for r in c.execute("pragma table_info(sample_values)")]; col='text' if 'text' in cols else 'value'
    dev=next((d for d,i in c.execute("select dev,device_id from devices") if i=='49163623021729157794'),None)
    def q(name,cl='value'):
        return c.execute(f"select r.t_exp,s.{cl} from sample_values s join records r on r.dev=s.dev and r.seq=s.seq where s.dev=? and s.var=? order by r.seq",(dev,var[name])).fetchall()
    why=dict(q('stirring_monitor.pulses',col)); secs=dict(q('stirring_monitor.pulses_s')); ev=q('stirring_monitor.evidence')
    for t,s in q('stirring_monitor.pulses_on',col):
        if why.get(t)!='wiggle': continue
        nxt=next((v for te,v in ev if te>t),None)
        if nxt is None: continue
        ds=[float(x) for x in str(s).split()]
        e='<3 s' if secs[t]<3 else ('3-7 s' if secs[t]<7 else '>=7 s')
        r='all<0.1' if max(ds)<0.1 else ('max 0.1-0.5' if max(ds)<0.5 else 'max>=0.5')
        o=out[(e,r)]; o[0]+=1; o[1]+=nxt<0
for k in sorted(out): print(k, f"{out[k][1]}/{out[k][0]} freed")
