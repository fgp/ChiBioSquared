import sqlite3,sys
db,slot=sys.argv[1],sys.argv[2]; t0=float(sys.argv[3]); t1=float(sys.argv[4])
slots={'M0':'63513592342893957734','M3':'12296622731729157794','M4':'49163623021729157794','M7':'51211625181728357670'}
c=sqlite3.connect(f'file:{db}?mode=ro',uri=True)
dev=c.execute("select dev from devices where device_id=?",(slots[slot],)).fetchone()[0]
names=['stirring_monitor.'+k for k in ('evidence','stirring_stuck','pulses','pulses_s','freeing','lam_o','lam_c','n_o','n_c','reads')]
rows={}
for seq,t,n,v in c.execute(f"select r.seq,r.t_exp,v.name,s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq join variables v on v.var=s.var where s.dev=? and r.t_exp between ? and ? and v.name in ({','.join('?'*len(names))}) order by r.seq",(dev,t0,t1,*names)):
    rows.setdefault(seq,[t,{}])[1][n.split('.',1)[1]]=v
for seq,(t,d) in sorted(rows.items()):
    if set(d)=={'stirring_stuck'}: continue
    print(f"{t:8.1f} "+' '.join(f"{k}={v:.3g}" if isinstance(v,float) else f"{k}={v}" for k,v in d.items()))
