"""Thermal model of a Chi.Bio vial and the two thermostat controllers."""
import math, random

# Plant (fitted to M0 dosing trains, 2026-12-18; heater gain cross-checked with
# the warm-up of 2026-12-10, K/tau = 0.030 C/s per unit duty).
A_HEAT = 0.035     # C/s per unit (lagged) duty
TAU_H = 30.0       # s, heater lag
TAU_LOSS = 2300.0  # s, loss time constant (2026-12-10 FOPDT fit)
B_RATIO = 0.20     # duty per ml/min of medium to hold the temperature

class Plant:
    def __init__(self, T0, t_amb, a=A_HEAT, tau_h=TAU_H, tau_loss=TAU_LOSS, b_ratio=B_RATIO, h0=0.0):
        self.T=T0; self.H=h0; self.a=a; self.tau_h=tau_h; self.tau=tau_loss
        self.b=b_ratio*a; self.t_amb=t_amb
    def step(self, u, q, dt=1.0):
        # q: medium inflow, ml/min (smeared over the mixing time)
        self.H += (u-self.H)*dt/self.tau_h
        self.T += dt*(self.a*self.H - (self.T-self.t_amb)/self.tau - self.b*q)

def t_amb_for(u0, T=37.0, a=A_HEAT, tau=TAU_LOSS):
    return T - a*u0*tau

class Legacy:
    """std/thermostat.rhai today (= legacy Thermostat() without its MPC term)."""
    period = 30.0
    name = 'current'
    def __init__(self, I0=0.0):
        self.I=I0; self.last_target=-1.0; self.u=0.0
    def on_dose(self, q): pass
    def run(self, ir, target, t):
        e=target-ir; I=self.I
        if abs(e)<2.0:
            I+=0.0005*self.period*e; p=0.25*e
        else:
            p=0.5*e
        if abs(target-self.last_target)>2.0: I=0.0
        I=min(max(I,0.0),1.0)
        self.I=I; self.last_target=target
        self.u=min(max(p+I,0.0),1.0)
        return self.u

class Proposed:
    """PI with conditional integration (anti-windup) instead of the band, and
    a learned feed-forward G*q for the medium dosed in the current cycle."""
    name = 'proposed'
    def __init__(self, I0=0.0, G0=0.0, kp=0.5, ki=0.001, period=10.0, g_max=0.6, ff=True, q_hold=60.0):
        self.I=I0; self.G=G0; self.kp=kp; self.ki=ki; self.period=period; self.g_max=g_max
        self.ff=ff; self.q=0.0; self.q_t=-1e9; self.q_hold=q_hold; self.u=0.0
    def on_dose(self, q, t):
        # the chemostat's `pumping` event: q = this cycle's pump1 rate (ml/min)
        self.q=q; self.q_t=t
    def run(self, ir, target, t):
        q = self.q if (self.ff and t-self.q_t < self.q_hold) else 0.0
        e=target-ir
        p=self.kp*e
        dI=self.ki*self.period*e
        sat_hi = self.u>=1.0 and e>0; sat_lo = self.u<=0.0 and e<0
        if not (sat_hi or sat_lo):
            if q>0:
                self.G=min(max(self.G+dI/q,0.0),self.g_max)
            else:
                self.I=min(max(self.I+dI,0.0),1.0)
        self.u=min(max(p+self.I+self.G*q,0.0),1.0)
        return self.u

def simulate(ctrl, plant, t0, t1, doses=(), target=lambda t:37.0, noise=0.15, seed=1,
             mix_s=20.0, glitch=0.0):
    """doses: list of (t, ml_delivered, rate_ml_min_commanded). Returns rows (t, T, ir_or_None, u)."""
    rnd=random.Random(seed)
    doses=sorted(doses); di=0; active=[]
    out=[]; u=getattr(ctrl,'u',0.0)
    t=t0
    while t<t1:
        while di<len(doses) and doses[di][0]<=t:
            tt,ml,rate=doses[di]; di+=1
            active.append((tt,ml))
            if hasattr(ctrl,'on_dose'):
                try: ctrl.on_dose(rate, t)
                except TypeError: ctrl.on_dose(rate)
        q=sum(ml*60.0/mix_s for tt,ml in active if t-tt<mix_s)
        active=[(tt,ml) for tt,ml in active if t-tt<mix_s]
        ir=None
        if (t-t0)%ctrl.period==0:
            ir=plant.T+rnd.gauss(0,noise)
            if glitch and rnd.random()<glitch: ir+=rnd.choice((-1,1))
            u=ctrl.run(ir,target(t),t)
        plant.step(u,q)
        out.append((t,plant.T,ir,u))
        t+=1
    return out
