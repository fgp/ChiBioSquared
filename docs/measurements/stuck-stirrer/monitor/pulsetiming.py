import sqlite3,sys,statistics as st
c=sqlite3.connect(f'file:{sys.argv[1]}?mode=ro',uri=True)
var={n:v for v,n in c.execute("select var,name from variables")}
def series(dev,name):
    return c.execute("select r.t_exp, s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq where s.dev=? and s.var=? order by r.seq",(dev,var[name])).fetchall()
errs=[]; rel=[]
for dev,did in c.execute("select dev,device_id from devices").fetchall():
    lv=series(dev,'hw.stir.level'); ons=series(dev,'stirring_monitor.pulses_on'); why=dict(series(dev,'stirring_monitor.pulses'))
    for t0,s in ons:
        ds=[float(x) for x in s.split()]
        seg=[x for x in lv if x[0]>=t0-0.01]
        # transitions until level leaves {0,1}
        tr=[]
        for t,v in seg:
            if v not in (0.0,1.0):
                if tr: break
                continue
            if not tr or tr[-1][1]!=v: tr.append((t,v))
        durs=[tr[i+1][0]-tr[i][0] for i in range(len(tr)-1)]
        # assign each segment to planned train in order: n pulses each 2 segments
        k=0; out=[]
        for d in durs:
            # nearest planned d among current or later trains
            while k+1<len(ds) and abs(d-ds[k+1])<abs(d-ds[k]) and abs(d-ds[k])>0.5*ds[k]: k+=1
            out.append((ds[k],d)); errs.append(d-ds[k]); rel.append(d/ds[k])
        print(did[-4:], round(t0,1), why.get(t0,''), ds, 'n_seg',len(durs), 'err ms (planned→actual) first 8:', [f'{p*1000:.0f}→{a*1000:.0f}' for p,a in out[:8]])
if errs:
    e=sorted(x*1000 for x in errs)
    print('segments',len(e),'error ms: median %.1f  p5 %.1f  p95 %.1f  max %.1f'%(st.median(e),e[len(e)//20],e[19*len(e)//20],e[-1]))
