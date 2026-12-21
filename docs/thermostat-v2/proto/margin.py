"""Linearised loop analysis: plant with true heater lag tau_true, controller = the
steady-state (E)KF built on tau_model + the control law. Loop broken at the plant input."""
import math, cmath, sys
sys.path.insert(0, '.')

def mat(n, m, v=0.0): return [[v]*m for _ in range(n)]
def eye(n): M = mat(n, n); [M[i].__setitem__(i, 1.0) for i in range(n)]; return M
def mm(A, B): return [[sum(A[i][k]*B[k][j] for k in range(len(B))) for j in range(len(B[0]))] for i in range(len(A))]
def tr(A): return [list(r) for r in zip(*A)]
def add(A, B, s=1.0): return [[a + s*b for a, b in zip(ra, rb)] for ra, rb in zip(A, B)]
def inv(A):
    n = len(A); M = [list(A[i]) + [1.0 if i == j else 0.0 for j in range(n)] for i in range(n)]
    for c in range(n):
        p = max(range(c, n), key=lambda r: abs(M[r][c])); M[c], M[p] = M[p], M[c]
        pv = M[c][c]; M[c] = [x / pv for x in M[c]]
        for r in range(n):
            if r != c:
                f = M[r][c]; M[r] = [x - f*y for x, y in zip(M[r], M[c])]
    return [row[n:] for row in M]

P = 30.0
def plant(a, lam, tau_h, sub=3000):
    """exact-ish ZOH discretisation of [T,h]: T'=a h - lam T, h'=(u-h)/tau_h."""
    Ac = [[-lam, a], [0.0, -1.0/tau_h]]; Bc = [[0.0], [1.0/tau_h]]
    dt = P / sub
    Phi = eye(2); Gam = [[0.0], [0.0]]
    Ad = add(eye(2), Ac, dt); Bd = [[Bc[i][0]*dt] for i in range(2)]
    # RK-free: many small Euler steps is accurate enough at sub=3000
    for _ in range(sub):
        Gam = add(mm(Ad, Gam), Bd); Phi = mm(Ad, Phi)
    return Phi, Gam

def controller(tau_m, k, a=70/2200, lam=1/2200, Q=(1e-5, 1e-6, 1e-7, 1e-8), R=0.0144, ekf=True, u0=0.17):
    """states [T, h, d, eta] (g dropped: no dosing). Returns A_c, K, G (u = G x)."""
    D = P; e = math.exp(-D/tau_m); c = tau_m/D*(1-e)
    hm = u0  # at steady state h = u
    n = 4 if ekf else 3
    F = eye(n); F[0][0] = 1 - lam*D; F[0][1] = a*D*c; F[0][2] = -a*D; F[1][1] = e
    if ekf: F[0][3] = a*D*hm
    B = mat(n, 1); B[0][0] = a*D*(1 - c); B[1][0] = 1 - e
    Qd = mat(n, n)
    for i in range(n): Qd[i][i] = Q[i if i < 3 else 3]*D
    H = [[1.0] + [0.0]*(n-1)]
    Pm = eye(n)
    for _ in range(3000):
        Pp = add(mm(mm(F, Pm), tr(F)), Qd)
        S = Pp[0][0] + R
        K = [[Pp[i][0]/S] for i in range(n)]
        Pm = add(Pp, mm(K, [Pp[0]]), -1.0)
    # law: u = us + k(Tr - Tp), Tp = T + a tau_m (h - us), us = d (eta=1, lin.)
    # linear part in x (Tr const): u = d - k T - k a tau_m h + k a tau_m d   (+ eta terms)
    G = [[-k, -k*a*tau_m, 1 + k*a*tau_m] + ([0.0] if ekf else [])]
    if ekf:
        # d u / d eta at eta=1 (numerically): us=d/eta, Tp = T + a eta tau (h - us), u = us + k/eta (Tr-Tp)
        def law(eta, T=37.0, h=u0, d=u0, Tr=37.0):
            us = d/eta; Tp = T + a*eta*tau_m*(h - us); return us + k/eta*(Tr - Tp)
        G[0][3] = (law(1+1e-6) - law(1-1e-6))/2e-6
    M = add(eye(n), mm(K, H), -1.0)
    Ac = mm(M, add(F, mm(B, G)))
    return Ac, K, G

def loop(z, Phi, Gam, Ac, K, G):
    n = len(Ac)
    Cz = mm(G, mm(inv_c(add_c(eye(n), Ac, -1/z)), K))[0][0]
    Pz = mm([[1, 0]], mm(inv_c(add_c(scal(eye(2), z), Phi, -1)), Gam))[0][0]
    return -Cz*Pz
def scal(A, s): return [[s*x for x in r] for r in A]
def add_c(A, B, s): return [[a + s*b for a, b in zip(ra, rb)] for ra, rb in zip(A, B)]
def inv_c(A):
    n = len(A); M = [list(A[i]) + [1.0 if i == j else 0.0 for j in range(n)] for i in range(n)]
    for c in range(n):
        p = max(range(c, n), key=lambda r: abs(M[r][c])); M[c], M[p] = M[p], M[c]
        pv = M[c][c]; M[c] = [x / pv for x in M[c]]
        for r in range(n):
            if r != c:
                f = M[r][c]; M[r] = [x - f*y for x, y in zip(M[r], M[c])]
    return [row[n:] for row in M]

def margins(tau_true, tau_m, k, ekf=True, **kw):
    Phi, Gam = plant(70/2200, 1/2200, tau_true)
    Ac, K, G = controller(tau_m, k, ekf=ekf, **kw)
    ws = [math.pi/P * 10**(-4 + 4*i/2000) for i in range(2001)]  # up to Nyquist
    Ls = [loop(cmath.exp(1j*w*P), Phi, Gam, Ac, K, G) for w in ws]
    pm = None; gm = None; wc = None
    for i in range(1, len(ws)):
        if abs(Ls[i-1]) >= 1 > abs(Ls[i]) and pm is None:
            pm = 180 + math.degrees(cmath.phase(Ls[i])); wc = ws[i]
            if pm > 180: pm -= 360
        ph0, ph1 = cmath.phase(Ls[i-1]), cmath.phase(Ls[i])
        if ph0 > 0 > ph1 and abs(ph0 - ph1) > math.pi and gm is None:  # crossing -180
            gm = -20*math.log10(abs(Ls[i]))
    return pm, gm, wc

if __name__ == '__main__':
    for ekf in (False, True):
        for tau_m, k in [(30, 0.5), (30, 0.35), (30, 0.25), (45, 0.35), (60, 0.35), (60, 0.25), (45, 0.25)]:
            row = []
            for tt in (10, 20, 30, 45, 60, 90):
                pm, gm, wc = margins(tt, tau_m, k, ekf=ekf)
                row.append(f"{tt}:{pm:5.1f}/{(gm if gm is not None else float('inf')):4.1f}")
            print(('EKF' if ekf else 'KF '), f"tau_m={tau_m} k={k}: ", '  '.join(row))
