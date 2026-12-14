# Stuck-bar monitor: the model

The model in `scripts/std/stirring_monitor.rhai`, and the proposed change
to its scoring (not implemented).

## 1. Current model

### Signals

Per cycle $t$, from the stirred measurement (on) and the settled one (off),
for the features $f \in \{s, c\}$:

$$
x_{s,t} = \ln\!\Big(\frac{\sigma_\text{on}}{\bar o_\text{on}} + \epsilon_\text{cv}\Big) - \ln\!\Big(\frac{\sigma_\text{off}}{\bar o_\text{off}} + \epsilon_\text{cv}\Big),
\qquad
x_{c,t} = \ln \ell_\text{on} - \ln \ell_\text{off},
$$

where $\bar o$ and $\sigma$ are the mean and SD of the 4 OD readings,
$\ell$ the LED C reading in the CLEAR band, and $\epsilon_\text{cv} = 10^{-4}$.
The settled parts alone are $y_{s,t} = \ln(\sigma_\text{off}/\bar o_\text{off} + \epsilon_\text{cv})$
and $y_{c,t} = \ln \ell_\text{off}$.

### Hidden state

$z_t \in \{\text{turning}, \text{stuck}\}$ is a Markov chain with

$$
P(z_t = \text{stuck} \mid z_{t-1} = \text{turning}) = \varepsilon = 10^{-5},
\qquad
P(z_t = \text{turning} \mid z_{t-1} = \text{stuck}) = \delta = 0.01 .
$$

### Learned quantities

Running averages with weight $\alpha_t = 1/\min(n_t, \tau)$, $\tau = 50$ cycles:

* the noise of two still measurements, every cycle (also while stuck):
  $\;v^0_f \leftarrow v^0_f + \alpha_t \big((y_{f,t} - y_{f,t-1})^2 - v^0_f\big)$, the square winsorised at $3^2 \max(v^0_f, F_f^2)$;
* the turning model $\mu_f$, $v_f$ (mean and variance of $x_f$);
* $\pi \in [0.02, 0.9]$, the share of turning cycles that look stuck.

**Warm-up:** the first $W = 20$ cycles are taken to be turning; then
$\mu_f = \mathrm{median}(x_f)$ and $v_f = (1.4826 \cdot \mathrm{MAD}(x_f))^2$.

### Scoring: one variance for both states

$$
V_f = \max\big(v_f,\; v^0_f,\; F_f^2\big), \qquad F_s = 0.3,\; F_c = 0.003,
$$

$$
\text{stuck: } x_f \sim \mathcal N(0, V_f), \qquad \text{turning: } x_f \sim \mathcal N(\mu_f, V_f).
$$

The log-likelihood ratio stuck : turning of feature $f$, and of the cycle:

$$
\lambda_f = \ln\frac{\mathcal N(x_f; 0, V_f)}{\mathcal N(x_f; \mu_f, V_f)} = \frac{\mu_f(\mu_f - 2x_f)}{2V_f},
\qquad
\Lambda = \mathrm{clip}_{\pm C}\Big(\sum_f \mathrm{clip}_{\pm C}(\lambda_f)\Big), \quad C = 4 .
$$

The turning model is a mixture: with probability $\pi$ a turning cycle looks
like a stuck one. The cycle's evidence is therefore

$$
L = \ln\frac{p(x \mid \text{stuck})}{(1-\pi)\, p(x \mid \text{turning}) + \pi\, p(x \mid \text{stuck})}
  = -\ln\!\big(\pi + (1-\pi)\, e^{-\Lambda}\big) \;\le\; -\ln \pi .
$$

### Filter

$$
p^-_t = p_{t-1}(1-\delta) + (1-p_{t-1})\,\varepsilon,
\qquad
\mathrm{logit}\, p_t = \mathrm{logit}\, p^-_t + L_t .
$$

The output `stirring_stuck` is $p_t$; the status says stuck when $p_t > 0.9$.

### Learning the turning model

Paused in proportion to the belief, and per cycle by the responsibility of
the "looks stuck" component:

$$
r_t = \frac{\pi}{\pi + (1-\pi)\, e^{-\Lambda_t}}, \qquad
a_t = \frac{1 - p_t}{\tau}, \qquad
\pi \leftarrow \pi + a_t (r_t - \pi),
$$

$$
d = \mathrm{clip}_{\pm 3\sqrt{V_f}}(x_f - \mu_f), \qquad
\mu_f \leftarrow \mu_f + a'_t d, \qquad
v_f \leftarrow (1 - a'_t)(v_f + a'_t d^2), \qquad a'_t = a_t (1 - r_t).
$$

### Detectability

The expected evidence per cycle if the bar is stuck:

$$
D = \min\Big(\sum_f \frac{\mu_f^2}{2V_f},\; -\ln \pi\Big);
$$

the status says "cannot tell" when $D < 0.3$.

### Weakness

$V_f$ is shared. On M3 (10 s cycles) $v_c \approx 0.22$ but $v^0_c \approx 10^{-6}$:
a stuck reading $x_c = 0$ is scored as if drawn with SD $0.47$ and counts
$\mu_c^2 / 2V_c \approx 0.7$ nats only.

## 2. Proposed model

Only the scoring and $D$ change: each state gets its own variance.

$$
V^0_f = \max\big(v^0_f,\; (F^0_f)^2\big), \quad F^0_s = 0.3,\; F^0_c = 0.005;
\qquad
V^1_f = \max\big(v_f,\; F_f^2\big),
$$

$$
\text{stuck: } x_f \sim \mathcal N(0, V^0_f), \qquad \text{turning: } x_f \sim \mathcal N(\mu_f, V^1_f),
$$

$$
\lambda_f = \ln\frac{\mathcal N(x_f; 0, V^0_f)}{\mathcal N(x_f; \mu_f, V^1_f)}
= \frac12 \ln\frac{V^1_f}{V^0_f} - \frac{x_f^2}{2V^0_f} + \frac{(x_f - \mu_f)^2}{2V^1_f} .
$$

$\Lambda$, $L$, the filter and the learning stay as in section 1
(the winsorising uses $V^1_f$). The detectability becomes the
Kullback–Leibler divergence of the stuck model from the turning one:

$$
D = \min\Big(\sum_f \min(K_f, C),\; -\ln \pi\Big), \qquad
K_f = \frac12\Big[\ln\frac{V^1_f}{V^0_f} + \frac{V^0_f}{V^1_f} + \frac{\mu_f^2}{V^1_f} - 1\Big].
$$

**Why $v^0$ is the stuck variance.** A stuck cycle's $x_f$ is the difference
of two still measurements, as is $y_{f,t} - y_{f,t-1}$. With independent
readings of variance $\sigma^2$ both have variance $2\sigma^2$; drift between
cycles makes $v^0$ somewhat larger, which widens the stuck model (the safe side).
The floor $F^0_c = 0.005$ covers the offset of about $+0.002$ between the
first and the second measurement seen in run 4.

**M3** ($\mu_c \approx 0.54$, $v_c \approx 0.22$, $V^0_c = 0.005^2$):

$$
x_c = 0: \;\; \lambda_c \approx \tfrac12\ln\frac{0.22}{2.5\cdot10^{-5}} + \frac{0.54^2}{2 \cdot 0.22} \approx 4.5 + 0.7 \;\to\; 4,
\qquad
x_c = 0.54: \;\; \lambda_c \approx -5800 \;\to\; -4 .
$$

After the mixture that is about $3$ nats per stuck cycle (now $0.7$).

**Guards.** (1) $\lambda_f$ and $\Lambda$ are clipped at $\pm 4$. (2) The
mixture caps a cycle at $-\ln\pi \approx 3$ nats ($\pi = 0.05$). (3) Between
turning cycles $p$ falls back to about $\varepsilon$, so
$\mathrm{logit}\, p^- \approx \ln\varepsilon \approx -11.5$; reaching
$p = 0.9$ ($\mathrm{logit}\, = 2.2$) takes about $14$ nats, i.e. at least
5 stuck-looking cycles in a row.

**New risk.** A turning cycle with $|x_c|$ within a few $\sqrt{V^0_c}$ of $0$
now gives the full $\approx 3$ nats (today a small fraction). The false-alarm
rate then depends on how often such cycles come 5 in a row, and on $\pi$
learning them. The replay of runs 3, 4 and 6 must show this before the
device.

## 3. Implemented: single readings, a sequential test per cycle

Sections 1 and 2 describe per-cycle features. The monitor now works on single
readings instead (user's design, 2026-12-14). The chemostat emits the
condition `chemostat.stirring` 5 s after each start of the stirrer; the
monitor holds it (the stirrer does not stop meanwhile) and takes single
readings, OD and LED C in turn, 0.5 s apart.

For a reading $r_i$ of kind $k \in \{o, c\}$, against the settled reference
$\bar r_k$ of the previous cycle (the mean of `od`'s 4 settled readings, or
the settled LED C reading; one dark reading per cycle):

$$
d_i = \ln r_i - \ln \bar r_k,
\qquad
\text{stuck: } d_i \sim \mathcal N(0, V^0_k),
\qquad
\text{turning: } d_i \sim \mathcal N(\mu_k, V^1_k).
$$

* $V^0_k = \max(w_k + \Delta_k,\; (F^0_k)^2)$, learned from the settled readings
  (also while stuck): $w_o$ the variance of one settled OD reading
  ($(\texttt{od.spread}/\texttt{od.raw})^2$), $w_c = 0$, and $\Delta_k$ the mean of
  $(\ln \bar r_{k,t} - \ln \bar r_{k,t-1})^2$, the change between cycles.
  $F^0_o = 0.003$, $F^0_c = 0.005$.
* $\mu_k$, $V^1_k = \max(v_k, (F^1_k)^2, V^0_k)$ are learned from the readings of
  turning cycles (weight $(1-p)(1-r)/100$ per reading); the warm-up (20 cycles
  of 4 readings) starts them at the median and MAD.
* A reading tells only if $|\mu_k| \ge \sqrt{V^1_k}$ or $V^1_k \ge 4 V^0_k$; then

$$
\lambda_i = \frac12 \ln\frac{V^1_k}{V^0_k} - \frac{d_i^2}{2V^0_k} + \frac{(d_i - \mu_k)^2}{2V^1_k},
\quad \text{clipped to } \pm 4,
$$

  else $\lambda_i = 0$.
* **Sequential stop:** after each reading $S = \sum_i \lambda_i$; the monitor
  stops measuring and releases `stirring` as soon as $S \le -4$ (the readings
  are $e^4 \approx 55$ times more likely stirred than still), else after 8
  readings.
* The cycle's evidence $\Lambda = \mathrm{clip}_{\pm 4}(S)$ goes through the
  $\pi$ mixture and the forward filter of section 1 unchanged.
* $D = \min\big(\sum_k K_k,\; -\ln\pi\big)$ with $K_k$ the KL divergence of
  section 2 per reading; "cannot tell" when $D < 0.3$.
* **Warm-up guard** (run 8: M4 was stuck from the start, and the warm-up took
  its still readings as "turning"): a warm-up cycle counts only if some reading
  has $|d_i| > 5\sqrt{V^0_k}$. Without one the cycle is skipped; after 20 such
  cycles in a row the status says that no vortex was seen (stuck, or a level
  at which the vortex misses the optics). `stirring_stuck` stays low then: with
  nothing learned the monitor cannot tell the two apart.
* **`armed`** $\in [0,1]$: the chance that a bar stuck from now on is
  believed stuck within $N = 10$ cycles. A stuck reading's evidence is
  $\mathrm{clip}_{\pm4}(c + a z^2 + b z)$, $z \sim \mathcal N(0,1)$, with
  $a = -\tfrac12 + \tfrac{V^0}{2V^1}$, $b = -\mu\sqrt{V^0}/V^1$,
  $c = \tfrac12\ln\tfrac{V^1}{V^0} + \tfrac{\mu^2}{2V^1}$; its mean and variance
  by 5-point Gauss–Hermite. A cycle's sum $S$ over 8 readings (4 per kind) is
  taken as normal; $\Lambda' = -\ln(\pi + (1-\pi)e^{-\mathrm{clip}_{\pm4}(S)})$
  again by Gauss–Hermite, mean $e_1$, variance $w$. The belief must rise from
  about $\varepsilon$ (where turning cycles keep it) to 0.9, i.e. by
  $R = \ln 9 - \ln\varepsilon - N\ln(1-\delta) \approx 13.8$ nats:
  $\text{armed} = \Phi\big((N e_1 - R)/\sqrt{N w}\big)$.
  Expected detection: about $R / e_1$ cycles, with $e_1 \le \min(4, -\ln\pi)$:
  about 5 cycles at $\pi = 0.05$.
* **Shaking** (user's design): from $p \ge 10^{-4}$ on (after one
  stuck-looking cycle; turning keeps $p \approx 10^{-7}$) the monitor sets
  `chemostat.shake` $= \mathrm{clip}_{[2,30]}\big(2 + 4\,(\mathrm{logit}\,p - \mathrm{logit}\,10^{-4})/3\big)$
  seconds; the chemostat runs that pulse train at its next start of the
  stirrer. A false positive costs a few seconds of pulses.
* **$\pi$** starts at 0.01, floor 0.002 (with up to 8 readings a turning
  bar rarely looks still in all), and learns only from cycles whose prior
  belief is below $10^{-4}$: an isolated still-looking cycle raises it, a run
  of them (a stuck bar, M4 run 9: $\pi$ rose from 0.035 to 0.12 and slowed
  the detection to 8 cycles) does not.
* **Wiggle and stuck mode** (user, 2026-12-14; replaces the shaking above and the
  shaking rounds). A binary decision. Uncertain ($5\cdot10^{-4} \le p \le 0.9$):
  a wiggle of $\mathrm{clip}_{[1,9]}\big(1 + 4(\mathrm{logit}\,p - \mathrm{logit}\,5\cdot10^{-4})/3\big)$
  seconds at the start of the next stirring phase, as at most 3 trains of at
  most 3 s with random pulse times. Surely stuck ($p > 0.9$): stuck mode; every
  stirring phase (up to 40 s) is rounds of one random 3 s train (pulse time
  0.05–2 s) and 4 readings, until a round's evidence reaches $-4$ (a vortex);
  then $p := 5\cdot10^{-4}$. Nothing is learned from the stuck rounds. The
  monitor drives the pulses itself through `chemostat.stir_override`, while it
  holds `stirring`; the chemostat only applies the override. The cycle's stop, settled measurement and pumping go on as usual.
* **Stuck mode sweeps** (user, 2026-12-15). Random 3 s trains did not free a
  hard-stuck M4 in 2 h; a sweep of pulse trains did (README, run 17). Stuck
  mode's rounds are now 30 trains of 1 s each, on = off, the half-period
  rising log-uniformly from 0.02 to 0.1 s in 180 steps (3 min per pass) (most releases followed pulses
  of 0.05–0.1 s; the longest that ever did was 0.43 s), going on across rounds
  and phases, then a
  check that stops at once at $\Lambda \le -4$ (a vortex), and at $\Lambda \ge 4$ only once it has a reading of each kind (one OD reading can miss the vortex: M3).

## 4. Implemented (2026-12-15): the readings of a phase scored together

Replaces the per-reading scoring of §3. Proposal and validation on run 10:
the model agent's `design.md` and `results.md` (scratchpad `model2/`); the
user asked for nothing more than a correct account of the readings taken one
at a time, also in the freeing rounds.

For the $n$ readings of kind $k$ in one stirring phase, with a common error
$c$ of the phase and a scatter $e_i$ of each reading:

$$\text{still: } d_i = c + e_i,\quad c \sim N(0, C_0),\ e_i \sim N(0, W_0) \qquad
\text{turning: } d_i = \mu + c + e_i,\quad c \sim N(0, C_1),\ e_i \sim N(0, W_1)$$

With $m = s/n$ and $SS = \max(q - n m^2, 0)$ from the running count $n$, sum
$s$ and sum of squares $q$:

$$\ell(n,s,q;\mu,W,C) = -\tfrac12\Big[(n-1)\ln W + \ln(W + nC) + \frac{SS}{W} + \frac{n(m-\mu)^2}{W+nC}\Big]$$

$$\Lambda = \sum_k \ell(\cdot; 0, W_0, C_0) - \ell(\cdot; \mu_k, W_1, C_1)$$

* $C_0 = \max(dv, F^2)$ (change of the settled reference between cycles),
  $W_0 = \max(w, F^2)$ for OD ($w$: $(\mathrm{od.spread}/\mathrm{od.raw})^2$),
  $W_0 = C_0$ for LED C (one settled shot per cycle); $W_1 = \max(w_1, W_0)$,
  $C_1 = \max(c_1, C_0)$.
* A phase stops once at least 4 readings (2 per kind) are taken and
  $\Lambda \le -4$, else at 8. The cycle's evidence $L = \mathrm{clip}_{\pm 4.7}(\Lambda)$ (4.7 since 2026-12-15: 3 still cycles to $p > 0.9$; the stop of the readings stays at 4)
  feeds the filter as before; $\pi$, the per-reading clips and the "tells"
  gate are gone. A stuck-mode round stops at $\Lambda \le -4$ from its first
  reading on.
* Learning from the first 4 readings, $a = (1-p)/50$ if $L < 0$, else 0; per
  kind $m$ their mean, $s_2 = (d_1-d_2)^2/2$:
  $\delta = \mathrm{clip}(m - \mu, \pm 3\sqrt{C_1 + W_1/n})$,
  $\mu \mathrel{+}= a\delta$, $c_1 \mathrel{+}= a(\delta^2 - w_1/n - c_1)$,
  $w_1 \mathrel{+}= a(\min(s_2, 9W_1) - w_1)$. Warm-up end: $\mu = \mathrm{median}(m)$,
  $w_1 = \mathrm{median}(s_2)/0.455$, $c_1 = \max((1.4826\,\mathrm{MAD}(m))^2 - w_1/2, 0)$.
* Wiggle only after a cycle with $L > 0$ and $5\cdot10^{-4} \le p \le 0.9$:
  $1 + 8\,(\mathrm{logit}\,p - \mathrm{logit}\,5\cdot10^{-4})/(\mathrm{logit}\,0.9 - \mathrm{logit}\,5\cdot10^{-4})$
  seconds. A new model starts at $p = \varepsilon$: without evidence the filter
  relaxes to $\varepsilon/(\varepsilon+\delta) = 10^{-3}$, above the wiggle threshold.
* `detectable` and `armed` from the mean and variance of a stuck phase's
  $\Lambda$ with 4 readings per kind (closed form, `stuck_moments`).

Run 10 (agent): the settled OD reference moves 1–3.5 % between cycles while
still readings within a phase agree to 0.1–0.4 %, so the common error matters;
0 of 211 turning cycles had evidence > 0; M3's OD alone misses the vortex for
a whole phase in 12 of 74 cycles, the LED settles it; simulated stuck bars are
believed after 4 cycles. Not validated: no real episode past $p = 0.9$, and
the 4-reading minimum on live data.
