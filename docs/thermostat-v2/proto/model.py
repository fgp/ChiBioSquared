"""Plant + scenario harness for thermostat controller prototypes (pure Python)."""
import math, random

class Plant:
    def __init__(s, K=70.0, tau=2200.0, tau_h=30.0, Ta=25.0, Tm=None, V=20.0, T0=25.0, mix_tau=0.0):
        s.K, s.tau, s.tau_h, s.Ta, s.V = K, tau, tau_h, Ta, V
        s.Tm = Ta if Tm is None else Tm
        s.T, s.h, s.u = T0, 0.0, 0.0
        s.mix_tau, s.pending = mix_tau, 0.0
    def step(s, dt):
        dec = math.exp(-dt / s.tau_h)
        mean = s.u + (s.h - s.u) * s.tau_h / dt * (1 - dec)
        s.h = s.u + (s.h - s.u) * dec
        tinf = s.Ta + s.K * mean
        s.T = tinf + (s.T - tinf) * math.exp(-dt / s.tau)
        if s.pending:
            q = s.pending * (1 - math.exp(-dt / s.mix_tau)); s.T -= q; s.pending -= q
    def dose(s, ml):
        if ml > 0:
            drop = s.T - (s.T * s.V + s.Tm * ml) / (s.V + ml)
            if s.mix_tau > 0: s.pending += drop
            else: s.T -= drop

class Sensor:
    def __init__(s, sigma=0.12, spike_p=0.02, spike=0.6, rng=None):
        s.sigma, s.spike_p, s.spike = sigma, spike_p, spike
        s.rng = rng or random.Random(1)
        s.fail = False
    def read(s, T):
        if s.fail: return None
        v = T + s.rng.gauss(0, s.sigma)
        if s.rng.random() < s.spike_p:
            v += s.spike * (1 if s.rng.random() < 0.5 else -1)
        return v

def run(ctrl, scen, seed=1, period=30.0, dt=1.0):
    """scen: dict with duration, target(t), rate(t) nominal ml/min, kappa, Tm, T0, fail(t)->bool, plant kwargs."""
    rng = random.Random(seed)
    p = Plant(T0=scen.get('T0', 37.0), Tm=scen.get('Tm'), **scen.get('plant', {}))
    sens = Sensor(sigma=scen.get('sigma', 0.12), spike_p=scen.get('spike_p', 0.02), rng=rng)
    kappa = scen.get('kappa', 1.0)
    kf = kappa if callable(kappa) else (lambda t: kappa)
    dur = scen['duration']
    cyc = 60.0
    dose_phase = scen.get('dose_phase', 17.0)
    tick_phase = scen.get('tick_phase', 3.0)
    ctrl.reset(scen)
    t = 0.0
    out = []
    next_tick = tick_phase
    next_dose = dose_phase
    acc, mins = [], []
    pump_log, pump_last = [0.0], [0.0]
    while t < dur:
        # events at this instant
        if t >= next_dose - 1e-9:
            r = scen['rate'](t)
            # pump randomness: slow OU drift of the log factor + per-dose scatter
            if r > 0:
                dtp = t - pump_last[0]; pump_last[0] = t
                rho = math.exp(-dtp / scen.get('drift_tau', 7200.0))
                pump_log[0] = pump_log[0] * rho + rng.gauss(0, scen.get('drift', 0.0) * math.sqrt(1 - rho * rho))
                fac = math.exp(pump_log[0] + rng.gauss(0, scen.get('jitter', 0.0)))
            else:
                fac = 1.0
            p.dose(kf(t) * fac * r * cyc / 60.0)
            ctrl.pumping(t, r)
            p.u = ctrl.u
            next_dose += cyc
        if t >= next_tick - 1e-9:
            sens.fail = scen.get('fail', lambda t: False)(t)
            y = sens.read(p.T)
            ctrl.tick(t, y, scen['target'](t))
            p.u = ctrl.u
            out.append((t, p.T, y, ctrl.u, scen['target'](t), scen['rate'](t), getattr(ctrl, 'diag', lambda: {})()))
            next_tick += period
        for (tc, kv) in scen.get('changes', []):
            if abs(t - tc) < dt / 2:
                for k_, v_ in kv.items(): setattr(p, k_, v_)
        acc.append(p.T)
        if len(acc) == 60:
            mins.append((t - 59.0, sum(acc) / 60.0, scen['target'](t))); acc.clear()
        p.step(dt)
        t += dt
    run.mins = mins
    return out

def metrics(out, t0=0.0, t1=None):
    rows = [o for o in out if o[0] >= t0 and (t1 is None or o[0] < t1)]
    errs = [o[1] - o[4] for o in rows]
    # deviation of the 2-reading (1 min) mean: the per-dose sawtooth removed
    me = [(errs[i] + errs[i+1]) / 2 for i in range(0, len(errs) - 1)]
    return dict(maxdev=max(abs(e) for e in errs), mdip=min(me), mover=max(me),
                rms=math.sqrt(sum(e*e for e in errs)/len(errs)),
                dutysd=sd([o[3] for o in rows]))

def sd(x):
    m = sum(x)/len(x); return math.sqrt(sum((v-m)**2 for v in x)/len(x))

def settle_time(out, t_step, tol=0.3, hold=600.0):
    """first time after t_step from which |T-target|<tol for `hold` s."""
    rows = [o for o in out if o[0] >= t_step]
    for i, o in enumerate(rows):
        if all(abs(q[1]-q[4]) < tol for q in rows[i:] if q[0] < o[0] + hold):
            return o[0] - t_step
    return float('inf')

def train_metrics(mins, rate, t_start, period):
    """per-train (on+off window) min/max of the 1-min mean deviation."""
    res = []
    t = t_start
    end = mins[-1][0]
    while t + period <= end + 60:
        w = [m[1] - m[2] for m in mins if t <= m[0] < t + period]
        if w: res.append((min(w), max(w)))
        t += period
    return res
