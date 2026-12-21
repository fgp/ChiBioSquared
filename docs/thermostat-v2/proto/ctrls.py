import math

def clamp(x, lo, hi): return max(lo, min(hi, x))

class LegacyPI:
    name = 'legacy PI'
    def reset(s, scen):
        s.I, s.last, s.u = 0.0, -1.0, 0.0
    def pumping(s, t, r): pass
    def tick(s, t, y, Tr):
        if y is None:
            s.I = max(s.I - 0.02, 0.0); s.u = clamp(s.I, 0, 1); return
        e = Tr - y
        I = s.I
        if abs(e) < 2.0:
            I += 0.0005 * 30 * e; P = 0.25 * e
        else:
            P = 0.5 * e
        if abs(Tr - s.last) > 2.0: I = 0.0
        else: I = clamp(I, 0.0, 1.0)
        s.I, s.last = I, Tr
        s.u = clamp(P + I, 0, 1)

class AdaptivePI:
    """Legacy PI + feed-forward G*r (r = nominal ml/min); while dosing the
    integral's increment goes to G ("split integral"). Optional: integral
    seeded on target changes instead of reset."""
    def __init__(s, seed_target=True, K_nom=70.0, r_min=0.05, split=1.0, name=None):
        s.seed_target, s.K_nom, s.r_min, s.split = seed_target, K_nom, r_min, split
        s.name = name or ('PI + adaptive FF' + (' + seed' if seed_target else ''))
    def reset(s, scen):
        s.I, s.G, s.last, s.u, s.r, s.r_t = 0.0, 0.0, -1.0, 0.0, 0.0, -1e9
        s.P = 0.0
    def rate(s, t):
        return s.r if t - s.r_t < 90.0 else 0.0
    def pumping(s, t, r):
        s.r, s.r_t = r, t
        s.u = clamp(s.P + s.I + s.G * r, 0, 1)
    def tick(s, t, y, Tr):
        r = s.rate(t)
        if y is None:
            s.I = max(s.I - 0.02, 0.0); s.P = 0.0
            s.u = clamp(s.I + s.G * r, 0, 1); return
        e = Tr - y
        if abs(e) < 2.0:
            inc = 0.0005 * 30 * e
            if r > s.r_min:
                s.G = max(s.G + s.split * inc / r, 0.0)
                s.I += (1 - s.split) * inc
            else:
                s.I += inc
            P = 0.25 * e
        else:
            P = 0.5 * e
        if s.last >= 0 and abs(Tr - s.last) > 2.0:
            s.I = clamp(s.I + (Tr - s.last) / s.K_nom, 0, 1) if s.seed_target else 0.0
        elif s.last < 0:
            s.I = 0.0
        s.I = clamp(s.I, 0.0, 1.0)
        s.last = Tr
        s.P = P
        s.u = clamp(P + s.I + s.G * r, 0, 1)
    def diag(s): return {'I': s.I, 'G': s.G}

# --- tiny linear algebra ---
def mm(A, B): return [[sum(A[i][k]*B[k][j] for k in range(len(B))) for j in range(len(B[0]))] for i in range(len(A))]
def tr(A): return [list(r) for r in zip(*A)]
def madd(A, B): return [[a+b for a, b in zip(ra, rb)] for ra, rb in zip(A, B)]

class KalmanCtrl:
    """Kalman filter on x = [T, h, d, g] + predicted-temperature control.
    T' = a(h - d) - lam (T - Tbar);  h' = (u - h)/tau_h;  d, g random walks;
    at a dose of nominal volume v: T -= g v.
    u = u_ss + k (Tr - T_pred), T_pred = T + a tau_h (h - u_ss),
    u_ss = d + lam (Tr - Tbar)/a + g r /(60 a)."""
    def __init__(s, a=70/2200, lam=1/2200, tau_h=30.0, Tbar=37.0, k=0.35, R=0.12**2,
                 qT=1e-5, qh=1e-6, qd=2e-8, qg=1e-5, P0=(1.0, 0.01, 0.04, 1.0), clip=3.0,
                 name='Kalman + predictive', ff_dose=True, phase=True):
        s.a, s.lam, s.tau_h, s.Tbar, s.k, s.R = a, lam, tau_h, Tbar, k, R
        s.q = [qT, qh, qd, qg]; s.P0 = P0; s.clip = clip; s.name = name; s.ff_dose = ff_dose; s.phase = phase
    def reset(s, scen):
        s.x = None; s.t = None; s.u = 0.0; s.r, s.r_t = 0.0, -1e9
        s.blind = None; s.Tr = None; s.prev_out = False; s.prev_nu = 0.0
    def rate(s, t): return s.r if t - s.r_t < 90.0 else 0.0
    def predict(s, t):
        if s.t is None: s.t = t; return
        D = t - s.t
        if D <= 0: return
        e = math.exp(-D / s.tau_h); c = s.tau_h / D * (1 - e)
        T, h, d, g = s.x
        hm = s.u + (h - s.u) * c
        s.x = [T * (1 - s.lam * D) + s.a * D * hm - s.a * D * d + s.lam * D * s.Tbar,
               s.u + (h - s.u) * e, d, g]
        F = [[1 - s.lam * D, s.a * D * c, -s.a * D, 0], [0, e, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1]]
        s.P = madd(mm(mm(F, s.P), tr(F)), [[s.q[i] * D if i == j else 0 for j in range(4)] for i in range(4)])
        s.t = t
    def uss(s, Tr, r):
        T, h, d, g = s.x
        return d + s.lam * (Tr - s.Tbar) / s.a + g * r / (60 * s.a)
    def control(s, t, Tr):
        r = s.rate(t)
        us = s.uss(Tr, r)
        T, h, d, g = s.x
        Tp = T + s.a * s.tau_h * (h - us)
        if s.phase and r > 0:
            # the feed-forward will make up the last dose by the next one: aim the
            # cycle's mean, not its peak, at the target
            ph = min((t - s.r_t) / 60.0, 1.0)
            Tp += g * r * (0.5 - ph)
        s.u = clamp(us + s.k * (Tr - Tp), 0, 1)
    def pumping(s, t, r):
        s.r, s.r_t = r, t
        if s.x is None: return
        s.predict(t)
        v = r  # nominal ml per 1-min cycle
        F = [[1, 0, 0, -v], [0, 1, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1]]
        s.x = [s.x[0] - s.x[3] * v] + s.x[1:]
        s.P = mm(mm(F, s.P), tr(F))
        if s.ff_dose and s.blind is None and s.Tr is not None:
            s.control(t, s.Tr)
    def tick(s, t, y, Tr):
        s.Tr = Tr
        if s.x is None:
            if y is None: s.u = 0.0; return
            s.x = [y, 0.0, 0.15, 0.0]; s.t = t
            s.P = [[s.P0[i] if i == j else 0 for j in range(4)] for i in range(4)]
            s.P[0][0] = s.R
        s.predict(t)
        if y is None:
            # blind: hold the estimated steady duty, decaying 0.02 per run
            if s.blind is None: s.blind = clamp(s.uss(Tr, s.rate(t)), 0, 1)
            s.blind = max(s.blind - 0.02, 0.0); s.u = s.blind; return
        s.blind = None
        S = s.P[0][0] + s.R
        nu = y - s.x[0]
        if s.clip:
            lim = s.clip * math.sqrt(S)
            out = abs(nu) > lim
            # a single outlier is clipped; two in a row in the same direction are real
            if out and not (s.prev_out and (nu > 0) == (s.prev_nu > 0)):
                nu_c = clamp(nu, -lim, lim)
            else:
                nu_c = nu
            s.prev_out, s.prev_nu = out, nu
            nu = nu_c
        Kg = [s.P[i][0] / S for i in range(4)]
        s.x = [s.x[i] + Kg[i] * nu for i in range(4)]
        s.P = [[s.P[i][j] - Kg[i] * s.P[0][j] for j in range(4)] for i in range(4)]
        s.x[3] = max(s.x[3], 0.0)
        s.control(t, Tr)
    def diag(s):
        return {} if s.x is None else {'That': s.x[0], 'h': s.x[1], 'd': s.x[2], 'g': s.x[3]}

class EKFCtrl(KalmanCtrl):
    """KalmanCtrl + heater efficiency eta (T' = a(eta h - d) - lam(T - Tbar)), extended KF."""
    def __init__(s, qe=1e-8, P0e=0.04, **kw):
        kw.setdefault('name', 'EKF (+heater gain)')
        super().__init__(**kw); s.qe, s.P0e = qe, P0e
        s.q = s.q + [qe]
    def predict(s, t):
        if s.t is None: s.t = t; return
        D = t - s.t
        if D <= 0: return
        e = math.exp(-D / s.tau_h); c = s.tau_h / D * (1 - e)
        T, h, d, g, n = s.x
        hm = s.u + (h - s.u) * c
        s.x = [T * (1 - s.lam * D) + s.a * D * (n * hm - d) + s.lam * D * s.Tbar, s.u + (h - s.u) * e, d, g, n]
        F = [[1 - s.lam * D, s.a * D * n * c, -s.a * D, 0, s.a * D * hm], [0, e, 0, 0, 0], [0, 0, 1, 0, 0], [0, 0, 0, 1, 0], [0, 0, 0, 0, 1]]
        s.P = madd(mm(mm(F, s.P), tr(F)), [[s.q[i] * D if i == j else 0 for j in range(5)] for i in range(5)])
        s.t = t
    def uss(s, Tr, r):
        T, h, d, g, n = s.x
        return (d + s.lam * (Tr - s.Tbar) / s.a + g * r / (60 * s.a)) / n
    def control(s, t, Tr):
        r = s.rate(t)
        us = s.uss(Tr, r)
        T, h, d, g, n = s.x
        Tp = T + s.a * n * s.tau_h * (h - us)
        if s.phase and r > 0:
            ph = min((t - s.r_t) / 60.0, 1.0)
            Tp += g * r * (0.5 - ph)
        s.u = clamp(us + s.k / n * (Tr - Tp), 0, 1)
    def pumping(s, t, r):
        s.r, s.r_t = r, t
        if s.x is None: return
        s.predict(t)
        v = r
        F = [[1 if i == j else 0 for j in range(5)] for i in range(5)]; F[0][3] = -v
        s.x = [s.x[0] - s.x[3] * v] + s.x[1:]
        s.P = mm(mm(F, s.P), tr(F))
        if s.ff_dose and s.blind is None and s.Tr is not None:
            s.control(t, s.Tr)
    def tick(s, t, y, Tr):
        s.Tr = Tr
        if s.x is None:
            if y is None: s.u = 0.0; return
            s.x = [y, 0.0, 0.15, 0.0, 1.0]; s.t = t
            P0 = list(s.P0) + [s.P0e]
            s.P = [[P0[i] if i == j else 0 for j in range(5)] for i in range(5)]
            s.P[0][0] = s.R
        s.predict(t)
        if y is None:
            if s.blind is None: s.blind = clamp(s.uss(Tr, s.rate(t)), 0, 1)
            s.blind = max(s.blind - 0.02, 0.0); s.u = s.blind; return
        s.blind = None
        S = s.P[0][0] + s.R
        nu = y - s.x[0]
        if s.clip:
            lim = s.clip * math.sqrt(S); out = abs(nu) > lim
            nu_c = clamp(nu, -lim, lim) if out and not (s.prev_out and (nu > 0) == (s.prev_nu > 0)) else nu
            s.prev_out, s.prev_nu = out, nu; nu = nu_c
        n = len(s.x)
        Kg = [s.P[i][0] / S for i in range(n)]
        s.x = [s.x[i] + Kg[i] * nu for i in range(n)]
        s.P = [[s.P[i][j] - Kg[i] * s.P[0][j] for j in range(n)] for i in range(n)]
        s.x[3] = max(s.x[3], 0.0); s.x[4] = clamp(s.x[4], 0.5, 2.0)
        s.control(t, Tr)
    def diag(s):
        return {} if s.x is None else dict(zip(['That', 'h', 'd', 'g', 'eta'], s.x))
