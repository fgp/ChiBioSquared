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
$\mu_f = \operatorname{median}(x_f)$ and $v_f = (1.4826 \cdot \operatorname{MAD}(x_f))^2$.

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
\Lambda = \operatorname{clip}_{\pm C}\Big(\sum_f \operatorname{clip}_{\pm C}(\lambda_f)\Big), \quad C = 4 .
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
\operatorname{logit} p_t = \operatorname{logit} p^-_t + L_t .
$$

The output is $\texttt{stirring\_stuck} = p_t$; the status says stuck when $p_t > 0.9$.

### Learning the turning model

Paused in proportion to the belief, and per cycle by the responsibility of
the "looks stuck" component:

$$
r_t = \frac{\pi}{\pi + (1-\pi)\, e^{-\Lambda_t}}, \qquad
a_t = \frac{1 - p_t}{\tau}, \qquad
\pi \leftarrow \pi + a_t (r_t - \pi),
$$

$$
d = \operatorname{clip}_{\pm 3\sqrt{V_f}}(x_f - \mu_f), \qquad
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
$\operatorname{logit} p^- \approx \ln\varepsilon \approx -11.5$; reaching
$p = 0.9$ ($\operatorname{logit} = 2.2$) takes about $14$ nats, i.e. at least
5 stuck-looking cycles in a row.

**New risk.** A turning cycle with $|x_c|$ within a few $\sqrt{V^0_c}$ of $0$
now gives the full $\approx 3$ nats (today a small fraction). The false-alarm
rate then depends on how often such cycles come 5 in a row, and on $\pi$
learning them. The replay of runs 3, 4 and 6 must show this before the
device.
