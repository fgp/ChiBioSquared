"""Warm-up cycles per reactor: first readings, wiggles, and when armed."""
import sqlite3,sys
c=sqlite3.connect(f'file:{sys.argv[1]}?mode=ro',uri=True)
var={n:v for v,n in c.execute("select var,name from variables")}
slots={'63513592342893957734':'M0','12296622731729157794':'M3','49163623021729157794':'M4','51211625181728357670':'M7'}
want=sys.argv[2] if len(sys.argv)>2 else 'M4'
for dev,did in c.execute("select dev,device_id from devices"):
    if slots.get(did)!=want: continue
    rows={}
    for seq,t,name,val in c.execute("select r.seq,r.t_exp,v.name,s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq join variables v on v.var=s.var where s.dev=? and v.name like 'stirring_monitor.%' order by r.seq",(dev,)):
        rows.setdefault(seq,{'t':t})[name.split('.',1)[1]]=val
    armed_t=None
    for seq in sorted(rows):
        r=rows[seq]
        if 'armed' in r and r['armed']>0 and armed_t is None: armed_t=r['t']
        if 'reads' in r or 'pulses' in r:
            if armed_t is not None and r['t']>armed_t+120: break
            print(f"{r['t']:7.1f}", {k:(round(v,3) if isinstance(v,float) else v) for k,v in r.items() if k in ('reads','first_o','first_c','still','pulses','pulses_s','evidence','n_o','n_c','lam_o','lam_c')})
    print('armed at', armed_t)
