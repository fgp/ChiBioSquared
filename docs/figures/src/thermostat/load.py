import sqlite3,collections,glob
def load(db):
    c=sqlite3.connect(db)
    q='''select r.dev, r.t_exp, v.name, s.value from sample_values s join records r on r.dev=s.dev and r.seq=s.seq join variables v on v.var=s.var order by r.dev, r.t_exp'''
    d=collections.defaultdict(lambda: collections.defaultdict(list))
    for dev,t,n,v in c.execute(q): d[dev][n].append((t,v))
    names=dict(c.execute('select dev,name from devices'))
    return d,names
