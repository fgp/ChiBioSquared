"""Phase margin, gain margin and min |1+L| of the EKF design and the legacy PI over the
true heater lag (report, section "Robustness against the heater lag")."""
import math, cmath
import margin as M

def margins(Ls, ws):
    mod = min(abs(1 + L) for L in Ls)
    pm = wc = None
    for i in range(1, len(Ls)):
        if abs(Ls[i - 1]) >= 1 > abs(Ls[i]):
            pm = 180 + math.degrees(cmath.phase(Ls[i])); wc = ws[i]; break
    gms = [1 / abs(Ls[i]) for i in range(1, len(Ls))
           if Ls[i - 1].imag * Ls[i].imag <= 0 and Ls[i].real < 0]
    gm = 20 * math.log10(min(gms)) if gms else float('inf')
    return pm, gm, mod, wc

ws = [math.pi / M.P * 10 ** (-5 + 5 * i / 3000) for i in range(3001)]
for label, tm in [('EKF believes 40 s', lambda tt: 40.0), ('EKF lag learnt', float)]:
    for tt in (10, 20, 30, 45, 60, 90):
        Phi, Gam = M.plant(70 / 2200, 1 / 2200, tt)
        Ac, K, G = M.controller(tm(tt), 0.5, ekf=True)
        Ls = [M.loop(cmath.exp(1j * w * M.P), Phi, Gam, Ac, K, G) for w in ws]
        print(label, tt, *('%.2f' % v for v in margins(Ls, ws)))
for tt in (10, 20, 30, 45, 60, 90):
    Phi, Gam = M.plant(70 / 2200, 1 / 2200, tt)
    Ls = []
    for w in ws:
        z = cmath.exp(1j * w * M.P)
        Pz = M.mm([[1, 0]], M.mm(M.inv_c(M.add_c(M.scal(M.eye(2), z), Phi, -1)), Gam))[0][0]
        Ls.append((0.25 + 0.015 / (1 - 1 / z)) * Pz)
    print('legacy PI', tt, *('%.2f' % v for v in margins(Ls, ws)))
