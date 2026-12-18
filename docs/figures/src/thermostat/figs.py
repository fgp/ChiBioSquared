import sys,os,csv; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from replay import *
from variants import *
from svgplot import *
HERE=os.path.dirname(os.path.abspath(__file__)); OUT=os.path.join(HERE,'..','..')+'/'
T0,T1=21600,27000
def hours(t): return (t-T0)/3600
# ---------- Figure 1: model vs observed, M0, current controller
dev=1; u0=0.19
rows=run(dev,Legacy(I0=u0),15000,29820,u0=u0,seed=1)
b=bins(rows,T0,T1); obs=observed(dev,T0,T1)
dl=[x for x in dose_list(dev) if T0<=x[0]<T1]
f=Figure(900,'Dosing disturbs the culture temperature: recorded vs model (M0, 2026-12-18)',
         'Today\'s thermostat. Recorded: 60-s means of hw.temp.ir and hw.heater.duty. Model: simulated replay of the same doses (section 3).',
         'time (h from 21600 s experiment time)',(0,hours(T1)))
p=f.panel(200,'IR temperature (°C)',(35.9,38.1)); p['hlines'].append((37,'target'))
p['items']+= [dict(kind='line',data=[(hours(a),v) for a,v,u in obs],color=BLUE),
              dict(kind='line',data=[(hours(a),ir) for a,T,ir,u in b],color=ORANGE)]
p['labels']+= [(obs[-1][1],'recorded',BLUE),(b[-1][2],'model (simulated)',ORANGE)]
p=f.panel(130,'heater duty',(0,0.8))
p['items']+= [dict(kind='line',data=[(hours(a),u) for a,v,u in obs],color=BLUE),
              dict(kind='line',data=[(hours(a),u) for a,T,ir,u in b],color=ORANGE)]
p['labels']+= [(obs[-1][2],'recorded',BLUE),(b[-1][3],'model',ORANGE)]
p=f.panel(70,'pump 1 (ml)',(0,2)); p['items'].append(dict(kind='bars',data=[(hours(t),ml) for t,ml,on in dl],color=DOSE,bw_px=2))
f.render(OUT+'thermostat-dosing-model-vs-recorded.svg')
# ---------- Figure 2: simulated current vs proposed on the same zigzag dosing
res={}
for lab,c in (('current',Legacy(I0=u0)),('proposed',Proposed(I0=u0))):
    rows=run(dev,c,15000,29820,u0=u0,seed=1)
    res[lab]=(bins(rows,T0,T1,10),bins(rows,T0,T1,60),c)
f=Figure(900,'Simulated: today\'s thermostat vs the proposed one on M0\'s zigzag dosing',
         'Same doses and model as above, IR noise sd 0.15 °C. Culture temperature in 10-s means (the model\'s true temperature, not the IR reading).',
         'time (h from 21600 s experiment time)',(0,hours(T1)),
         note='Proposed: P 0.5, I 0.001/s, every 10 s, anti-windup, learned feed-forward G (learning since the first dose at 16753 s).')
p=f.panel(200,'culture temperature (°C)',(35.9,38.1)); p['hlines'].append((37,'target'))
p['items']+= [dict(kind='line',data=[(hours(a),T) for a,T,ir,u in res['current'][0]],color=BLUE,w=1.5),
              dict(kind='line',data=[(hours(a),T) for a,T,ir,u in res['proposed'][0]],color=ORANGE,w=1.5)]
p['labels']+= [(res['current'][0][-1][1],'today',BLUE),(res['proposed'][0][-1][1],'proposed',ORANGE)]
p=f.panel(130,'heater duty (60-s mean)',(0,0.8))
p['items']+= [dict(kind='line',data=[(hours(a),u) for a,T,ir,u in res['current'][1]],color=BLUE),
              dict(kind='line',data=[(hours(a),u) for a,T,ir,u in res['proposed'][1]],color=ORANGE)]
p['labels']+= [(res['current'][1][-1][3],'today',BLUE),(res['proposed'][1][-1][3],'proposed',ORANGE)]
p=f.panel(70,'pump 1 (ml)',(0,2)); p['items'].append(dict(kind='bars',data=[(hours(t),ml) for t,ml,on in dl],color=DOSE,bw_px=2))
f.render(OUT+'thermostat-zigzag-simulated.svg')
# ---------- Figure 3: learning G over the whole dosing period
c=Proposed(I0=u0); rows=[]
# record G over time
import model
p_=Plant(37.0,t_amb_for(u0),h0=u0)
gs=[]
class Rec(Proposed):
    def run(self,ir,target,t):
        u=super().run(ir,target,t); gs.append((t,self.G,self.I)); return u
c=Rec(I0=u0)
rows=simulate(c,p_,15000,29820,doses=[x for x in dose_list(dev) if x[0]>=15000],seed=1)
allb=bins(rows,15000,29820,60)
dla=[x for x in dose_list(dev)]
H=lambda t:(t-15000)/3600
f=Figure(900,'Simulated: the feed-forward gain G learns within the first dosing trains (M0)',
         'G in heater duty per (s of pump-1 run time per minute); the integral I carries the undosed heat loss. The dashed line is G fitted from the recorded data (0.21).',
         'time (h from 15000 s experiment time)',(0,H(29820)))
p=f.panel(150,'gain / integral',(0,0.45)); p['hlines'].append((0.21,''))
p['items']+=[dict(kind='line',data=[(H(t),g) for t,g,i in gs[::3]],color=ORANGE),dict(kind='line',data=[(H(t),i) for t,g,i in gs[::3]],color=AQUA)]
p['labels']+=[(gs[-1][1],'G',ORANGE),(gs[-1][2],'I',AQUA)]
p=f.panel(70,'pump 1 (ml)',(0,2)); p['items'].append(dict(kind='bars',data=[(H(t),ml) for t,ml,on in dla],color=DOSE,bw_px=1))
f.render(OUT+'thermostat-feedforward-learning.svg')
# ---------- Figure 4: warm-up, recorded M2 (2026-12-10) vs model
r=list(csv.DictReader(open(os.path.join(HERE,'..','..','..','measurements','')+'thermostat-convergence-2026-12-10-M2.csv')))
m2=[(float(x['t_s']),float(x['ir_meas']),float(x['heater.duty'])) for x in r]
def warm(ctrl,a=0.029,target=35.0,T0_=25.5,u_end=0.126):
    tau=(target-T0_)/(a*u_end)
    pl=Plant(T0_,T0_,a=a,tau_loss=tau,h0=0.0)
    return simulate(ctrl,pl,0,1500,target=lambda t:target,noise=0.10,seed=3)
wc=bins(warm(Legacy()),0,1500,10); wp=bins(warm(Proposed()),0,1500,10)
M=lambda t:t/60
f=Figure(900,'Warm-up from room temperature to 35 °C: recorded (M2, 2026-12-10) and simulated',
         'Model heater gain 0.029 °C/s (fitted to this warm-up); dashed grey line: target. Simulated lines are the model\'s true temperature; recorded are single IR readings.',
         'time (min)',(0,25))
p=f.panel(220,'temperature (°C)',(25,36)); p['hlines'].append((35,''))
p['items']+=[dict(kind='dots',data=[(M(t),v) for t,v,u in m2 if t<=1500],color=BLUE,r=2.5),
             dict(kind='line',data=[(M(a),T) for a,T,ir,u in wc],color=ORANGE),
             dict(kind='line',data=[(M(a),T) for a,T,ir,u in wp],color=AQUA,dash=True)]
p['labels']+=[(33.0,'recorded (today\'s)',BLUE),(34.0,'model, today\'s',ORANGE),(35.0,'model, proposed',AQUA)]
p=f.panel(120,'heater duty',(0,1.05))
p['items']+=[dict(kind='dots',data=[(M(t),u) for t,v,u in m2 if t<=1500],color=BLUE,r=2.5),
             dict(kind='line',data=[(M(a),u) for a,T,ir,u in wc],color=ORANGE),
             dict(kind='line',data=[(M(a),u) for a,T,ir,u in wp],color=AQUA,dash=True)]
f.render(OUT+'thermostat-warmup.svg')
print('done')
