import math
from ctrls import clamp, mm, tr, madd

class EKF6:
    """x = [T, h, d, g, eta, s], tau_h = exp(s). Numeric Jacobians."""
    def __init__(s, a=70/2200, lam=1/2200, Tbar=37.0, k=0.5, R=0.12**2, tau0=40.0, s_sd=0.6,
                 Q=(1e-5, 1e-6, 1e-7, 1e-5, 1e-8, 1e-6), P0=(None, 0.01, 0.04, 1.0, 0.04, None),
                 clip=3.0, phase=True, est_eta=True, est_tau=True, name=None):
        s.a, s.lam, s.Tbar, s.k, s.R = a, lam, Tbar, k, R
        s.tau0, s.s_sd = tau0, s_sd
        s.Q = list(Q); s.P0 = list(P0); s.clip = clip; s.phase = phase
        s.est_eta, s.est_tau = est_eta, est_tau
        if not est_eta: s.Q[4] = 0.0
        if not est_tau: s.Q[5] = 0.0
        s.name = name or f'EKF6 tau0={tau0} k={k}'
    def reset(s, scen):
        s.x = None; s.t = None; s.u = 0.0; s.r, s.r_t = 0.0, -1e9
        s.blind = None; s.Tr = None; s.prev_out = False; s.prev_nu = 0.0
    def rate(s, t): return s.r if t - s.r_t < 90.0 else 0.0
    def f(s, x, u, D):
        T, h, d, g, n, sl = x
        tau = math.exp(sl)
        e = math.exp(-D / tau); c = tau / D * (1 - e)
        hm = u + (h - u) * c
        return [T * (1 - s.lam * D) + s.a * D * (n * hm - d) + s.lam * D * s.Tbar,
                u + (h - u) * e, d, g, n, sl]
    def predict(s, t):
        if s.t is None: s.t = t; return
        D = t - s.t
        if D <= 0: return
        x0 = s.x; fx = s.f(x0, s.u, D)
        n = 6; F = [[0.0]*n for _ in range(n)]
        for j in range(n):
            dx = 1e-6 * max(1.0, abs(x0[j]))
            xp = list(x0); xp[j] += dx
            fp = s.f(xp, s.u, D)
            for i in range(n): F[i][j] = (fp[i] - fx[i]) / dx
        s.x = fx
        s.P = madd(mm(mm(F, s.P), tr(F)), [[s.Q[i] * D if i == j else 0 for j in range(n)] for i in range(n)])
        s.t = t
    def uss(s, Tr, r):
        T, h, d, g, n, sl = s.x
        return (d + s.lam * (Tr - s.Tbar) / s.a + g * r / (60 * s.a)) / n
    def control(s, t, Tr):
        r = s.rate(t); us = s.uss(Tr, r)
        T, h, d, g, n, sl = s.x
        Tp = T + s.a * n * math.exp(sl) * (h - us)
        if s.phase and r > 0:
            ph = min((t - s.r_t) / 60.0, 1.0); Tp += g * r * (0.5 - ph)
        s.u = clamp(us + s.k / n * (Tr - Tp), 0, 1)
    def pumping(s, t, r):
        s.r, s.r_t = r, t
        if s.x is None: return
        s.predict(t)
        F = [[1.0 if i == j else 0.0 for j in range(6)] for i in range(6)]; F[0][3] = -r
        s.x = [s.x[0] - s.x[3] * r] + s.x[1:]
        s.P = mm(mm(F, s.P), tr(F))
        if s.blind is None and s.Tr is not None: s.control(t, s.Tr)
    def tick(s, t, y, Tr):
        s.Tr = Tr
        if s.x is None:
            if y is None: s.u = 0.0; return
            s.x = [y, 0.0, 0.15, 0.0, 1.0, math.log(s.tau0)]; s.t = t
            P0 = list(s.P0); P0[0] = s.R; P0[5] = s.s_sd**2 if s.est_tau else 0.0
            if not s.est_eta: P0[4] = 0.0
            s.P = [[P0[i] if i == j else 0.0 for j in range(6)] for i in range(6)]
        s.predict(t)
        if y is None:
            if s.blind is None: s.blind = clamp(s.uss(Tr, s.rate(t)), 0, 1)
            s.blind = max(s.blind - 0.02, 0.0); s.u = s.blind; return
        s.blind = None
        S = s.P[0][0] + s.R; nu = y - s.x[0]
        lim = s.clip * math.sqrt(S); out = abs(nu) > lim
        nu_c = clamp(nu, -lim, lim) if out and not (s.prev_out and (nu > 0) == (s.prev_nu > 0)) else nu
        s.prev_out, s.prev_nu = out, nu
        K = [s.P[i][0] / S for i in range(6)]
        s.x = [s.x[i] + K[i] * nu_c for i in range(6)]
        s.P = [[s.P[i][j] - K[i] * s.P[0][j] for j in range(6)] for i in range(6)]
        s.x[3] = max(s.x[3], 0.0); s.x[4] = clamp(s.x[4], 0.5, 2.0)
        s.x[5] = clamp(s.x[5], math.log(5.0), math.log(200.0))
        s.control(t, Tr)
    def diag(s):
        return {} if s.x is None else dict(zip(['That', 'h', 'd', 'g', 'eta', 'tau'], s.x[:5] + [math.exp(s.x[5])]))
