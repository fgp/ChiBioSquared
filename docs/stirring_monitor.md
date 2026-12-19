# The stirring monitor

`scripts/std/stirring_monitor.rhai` detects a stuck stir bar and frees it.
This document explains its design: what it relies on from other scripts,
how it measures, the statistical model, how it responds, the evidence from
the device behind its choices, and what is still open. The script is the
source of truth; where this document and the script disagree, the script
is right and this document is out of date.

The user's view (controller variables, status texts) is in
[controlscripts.md 10.7a](controlscripts.md#107a-stirring_monitor). The
measurements behind the design are in
[measurements/stuck-stirrer/README.md](measurements/stuck-stirrer/README.md),
the remaining plan in
[measurements/stuck-stirrer/plan.md](measurements/stuck-stirrer/plan.md).

## 1. Purpose and priorities

The stirrer is a small fan with two magnets under the vial
([hardware.md 4.4](hardware.md#44-stirrer)). Its field drags a stir bar.
Sometimes the bar does not follow: the fan turns, the bar lies still. A bar
that stays stuck leaves the culture unmixed for hours. The monitor notices
this and tries to free the bar.

The user's priorities, in order:

1. **Stay out of the way while nothing is stuck.** A turning bar costs 4
   single readings (about 5 s) in each stirring phase and one dark and one
   LED reading in each settled phase. No pulses, no extra stops, no delay
   of the cycle in the normal case. A false alarm costs a wiggle of a
   second or two.
2. **Orthogonal modules.** The chemostat offers hooks only: a condition
   while it stirs steadily and an override of the stirring level. It knows
   nothing about stuck bars. All detection and freeing is in the monitor, so
   a user can replace the monitor with another script without touching the
   chemostat. The same holds for `od`: it publishes its raw readings for
   anyone, and knows nothing of the monitor.
3. **Learn, don't threshold.** What a stirred culture looks like to the
   optics depends on the reactor, the medium, the volume and the stirring
   level. At many levels the vortex does not reach the optics at all. So the
   monitor learns, per reactor (each reactor runs its own instance) and per
   stirring level, how stirred readings differ from settled ones, from the
   culture actually in the vial. A change of the stirring level starts a new
   model; a change of medium is followed by the slow forgetting (50 cycles)
   or, faster, by the Relearn button. There are no fixed thresholds on raw
   counts.

## 2. Interfaces with other scripts

| Interface | Owner | What the monitor does with it |
|---|---|---|
| condition `chemostat.stirring` | `chemostat` | emitted 5 s after the stirrer starts (the HAL's spin-up takes at most 3 s). The monitor holds it while it measures or pulses. While anybody holds it the stirrer does not stop, as `chemostat.settled` holds off the pumping. The hold has a limit (section 5.3), so a stalled monitor delays the cycle by at most that |
| condition `chemostat.settled` | `chemostat` | emitted 5 s after the stirrer stops. The monitor holds it (at most 10 s) for one dark and one LED C reading |
| `chemostat.stir_override` | `chemostat` declares it; the monitor claims it with `own(["chemostat.stir_override"])` | −1: none. 0 to 1: the stirrer runs at this level instead of `stir_level`, at once, but only while somebody holds `stirring`. Without a holder the chemostat ignores it, and the release of `stirring` returns the stirrer to `stir_level`. Because the monitor owns it, the runtime sets it back to −1 when the monitor is deactivated, so a pulse train cut off in the middle cannot leave the stirrer pulsing (test `stirring_monitor_deactivated_while_wiggling_releases_the_override`) |
| `chemostat.stir_level` | `chemostat` | read at each settled phase; a new level starts a new model |
| `od.raw`, `od.spread` | `od` | the mean and the SD of the 4 settled OD readings. `od` publishes them every cycle, also before its calibration and, once the temperature is right, during it (run 11 measured nothing for 20 minutes because `od` then only published calibrated values). The monitor reacts to `updated("od.spread")` |
| LED C, band `CLEAR` | HAL (`measure`) | the monitor's own measurements: LED C at 0.1, gain index 9 (256×), 255 steps; minus a dark reading with the same settings |
| controller variables `stirring_stuck`, `armed`, `detectable`, `status`, `wiggles`, `wiggle_s`, `wiggle_on`, event `relearn` | monitor | section 4.8 and [controlscripts.md 10.7a](controlscripts.md#107a-stirring_monitor) |

**The ordering guarantee the chemostat relies on.** The chemostat's minute
tick uses `clear_events`
([controlscripts.md 3.7](controlscripts.md#37-starting-afresh-clear_events)):
before the tick runs, the runtime drops the chemostat's queued events,
including a `released("stirring")` that was still waiting. The tick then
decides from `is_held("stirring")`. This is safe because a release takes the
condition out of `is_held` and queues its `released` event in one step, and
the drop happens before the handler sees the conditions. So a release whose
event was dropped is already not held for the tick (it stops the stirrer
itself), and a release that comes later is handled after the tick. The
monitor needs nothing from this beyond releasing `stirring` when it is done.

**Why the override goes through the chemostat.** The chemostat owns the
stirrer (`hw.stir`). A second writer would fight it. The override keeps one
owner, and making it depend on the hold means a value left behind (a failed
run in the middle of a train) cannot move the stirrer once the hold ends.
The cost is one more script thread per pulse; run 11 measured the timing at
the chemostat's writes: median +0.4 ms, 90 % within ±12 ms, outliers up to
+155 ms. That is fine for the wiggles' pulses of 50–100 ms.

## 3. Measurements

A stuck bar does not move at all (section 6). While it should stir, the
culture is as still as after the stop. So the monitor compares readings
taken while the chemostat stirs with readings of the settled culture.

**Settled phase** (the monitor holds `settled`): one dark reading and one
LED C reading in the `CLEAR` band, in one measurement. The LED value is
$\max(\text{LED} - \text{dark}, 1)$. `od` takes its 4 OD readings in the same
phase. The cycle's reference is

$$
\bar r_o = \texttt{od.raw}, \qquad \bar r_c = \text{LED C} - \text{dark}.
$$

The dark value is kept and subtracted from the next stirring phase's LED
readings. One dark reading per cycle is enough: it is taken with whatever
light is on, and normally nothing is.

**Stirring phase** (the monitor holds `stirring`): single readings, one OD
reading (`measure(#{ od: 1 })`) and one LED C reading in turn, 0.5 s apart
(room for other scripts' measurements). The first is OD. Each reading $r$
of kind $k \in \{o, c\}$ gives

$$
d = \ln r - \ln \bar r_k ,
$$

the log ratio against the previous settled reference. After each reading
the monitor computes the evidence of all the phase's readings so far
(section 4.3), and stops:

* once at least `MIN_READS` = 4 readings (2 OD, 2 LED; the user's choice)
  are taken and the evidence shows the stirred culture clearly,
  $\Lambda \le -\text{STOP} = -4$ nats ($e^4 \approx 55$ times more likely
  stirred than still);
* else after `MAX_READS` = 8.

A turning bar thus costs 4 readings, a stuck one 8 (about 12 s; in a
one-minute cycle that is within the normal stirring). The minimum of 4 is
not there for the decision but for learning: the model learns from the
first 4 readings of each phase, which the stop does not select (section 4.6).

In the warm-up (section 4.7) a phase always takes exactly 4 readings.

Single readings instead of `od`'s 4-reading measurement: they let the
monitor stop as soon as the answer is clear, and the LED reading, which
sees the vortex best, comes second instead of after 4.5 s of OD.

## 4. The detection model

### 4.1 Two states, two distributions

For the readings of kind $k$ in one stirring phase the model has two
states.

* **Still** (stuck): the readings scatter around the settled reference.
* **Stirred** (turning): they scatter around a learned mean shift $\mu_k$,
  with their own, learned variance.

The readings of one phase share an error $c$ (the reference itself is one
noisy measurement, and the culture drifts between cycles), and each has its
own scatter $e_i$:

$$
\text{still: } d_i = c + e_i,\quad c \sim \mathcal N(0, C^0_k),\; e_i \sim \mathcal N(0, W^0_k);
\qquad
\text{stirred: } d_i = \mu_k + c + e_i,\quad c \sim \mathcal N(0, C^1_k),\; e_i \sim \mathcal N(0, W^1_k).
$$

The common error matters. In run 10 the settled OD reference moved 1–3.5 %
between cycles, while still readings within a phase agreed to 0.1–0.4 %.
Treating the readings as independent would count the same error several
times.

Both the mean and the spread carry evidence. On M0 the vortex shifts the LED
reading; on other reactors at other levels a turning bar shows mostly as
readings that jump (run 3), with a mean close to the settled one. A stuck
bar's readings are both close to the reference and close to each other.

The variances (`vars` in the script), with floors $F_o = 0.003$,
$F_c = 0.005$:

$$
C^0_k = \max(\Delta_k, F_k^2), \qquad
W^0_o = \max(w_o, F_o^2), \qquad W^0_c = C^0_c,
$$

$$
W^1_k = \max(w^1_k, W^0_k), \qquad C^1_k = \max(c^1_k, C^0_k).
$$

* $\Delta_k$ is the mean square change of the settled reference between
  cycles, $(\ln\bar r_{k,t} - \ln\bar r_{k,t-1})^2$.
* $w_o$ is the variance of one settled OD reading, $(\texttt{od.spread}/\texttt{od.raw})^2$.
* The LED has one settled shot per cycle, so its own scatter is not seen
  apart from $\Delta_c$ (which contains it twice). $W^0_c = C^0_c$ is the
  safe side: a wider still model.
* The floor $F_c = 0.005$ covers an offset of about +0.002 seen between two
  LED shots (run 4).
* The stirred variances are at least the still ones: stirring does not make
  the readings calmer than the settled culture's own noise.

### 4.2 The likelihood of a phase's readings

With $n$ readings of kind $k$, their mean $m = s/n$ and
$SS = \max(q - n m^2, 0)$ from the running count $n$, sum $s$ and sum of
squares $q$, the log-likelihood (without the $2\pi$ terms) under mean $\mu$,
scatter $W$ and common error $C$ is

$$
\ell(n, s, q; \mu, W, C) = -\frac12\Big[(n-1)\ln W + \ln(W + nC) + \frac{SS}{W} + \frac{n(m-\mu)^2}{W+nC}\Big].
$$

This is exact for the model of 4.1: the deviations from the mean carry only
$W$, the mean carries $W/n + C$.

### 4.3 The evidence of a phase

The evidence still : stirred of the readings so far is

$$
\Lambda = \sum_{k \in \{o,c\}} \Big[\ell(n_k, s_k, q_k; 0, W^0_k, C^0_k) - \ell(n_k, s_k, q_k; \mu_k, W^1_k, C^1_k)\Big],
$$

with a kind that has no reading yet contributing 0. Positive means still
(stuck), negative stirred. Because the likelihood is that of all readings
taken, the actual number of readings enters exactly: 2, 3 or 8 readings
are scored correctly, and stopping early (a likelihood-ratio stopping rule)
does not bias the ratio. Nothing is clipped per reading.

### 4.4 The cap per phase

The phase's evidence enters the filter clipped:

$$
L = \mathrm{clip}_{[-\text{CLIP},\, \text{CLIP}]}(\Lambda), \qquad \text{CLIP} = 4.7 \text{ nats}.
$$

A stuck phase often gives $\Lambda$ of tens or thousands of nats (M4: LED
$+2\cdot10^4$ to $+1.3\cdot10^5$). Without the cap one odd phase would decide
alone. With the cap the decision needs several phases in a row. 4.7 is
chosen so that exactly 3 still phases are needed: from the resting belief
$p \approx \varepsilon$ (4.5) the log-odds must rise from
$\ln\varepsilon \approx -11.5$ to $\mathrm{logit}\,0.9 = 2.2$, by about 13.7
nats. Two phases at the cap give 9.4 (belief 0.11), three give 14.1 (belief
0.93). One gives about $10^{-3}$.

The stop of the readings (STOP = 4) is separate from the cap: it says when
the phase has seen enough, not how much the phase counts.

### 4.5 The two-state filter

The hidden state $z_t \in \{\text{turning}, \text{stuck}\}$ is a Markov
chain:

$$
P(\text{turning} \to \text{stuck}) = \varepsilon = 10^{-5}, \qquad
P(\text{stuck} \to \text{turning}) = \delta = 0.01
$$

per cycle. The forward filter, per scored stirring phase:

$$
p^-_t = p_{t-1}(1-\delta) + (1 - p_{t-1})\,\varepsilon, \qquad
\mathrm{logit}\, p_t = \mathrm{clip}_{\pm 500}\big(\mathrm{logit}\, p^-_t + L_t\big).
$$

$p_t$ is `stirring_stuck`. A new model starts at $p = \varepsilon$.

* $\varepsilon$ sets the false-alarm rate: it is the floor the belief
  returns to between still-looking phases.
* A turning bar gives $L \approx -4.7$ every phase and keeps the belief near
  $\varepsilon e^{-4.7} \approx 10^{-7}$.
* Without evidence the filter relaxes to
  $\varepsilon/(\varepsilon + \delta) \approx 10^{-3}$. That is above the
  wiggle threshold, which is why a wiggle needs a phase that looked still
  (section 5.1).

There is no mixture component (no share $\pi$ of turning phases that look
still). An earlier version had one; it was dropped with the joint scoring of
a phase's readings, since a turning bar rarely looks still in all of up to
8 readings, and the cap (section 4.4) already bounds one phase's weight.

### 4.6 What is learned, and when

**From the settled readings, every cycle** (`settle`):
the reference $\bar r_k$, the dark value, $w_o$ and $\Delta_k$, as running
means with weight $a = 1/\min(n_0, \tau)$, $\tau = 50$ cycles, $n_0$ the
number of settled cycles of this model. After the first 5 cycles a change
$(\ln\bar r_{k,t} - \ln\bar r_{k,t-1})^2$ is winsorised at
$3^2 \max(\Delta_k, F_k^2)$, so one jump (a bubble, a refill) does not
widen the still model for 50 cycles.

**From the stirring readings, after the warm-up** (`judge`): $\mu_k$,
$w^1_k$, $c^1_k$, from the first 4 readings of the phase. Per kind, with $m$ the mean of its readings, $n$ their
number and $s_2 = (d_1 - d_2)^2/2$ the pair variance of the first two
(the stop depends on the readings: those after the fourth come only from
phases that were not yet clearly stirred, and would pull the model towards
still):

$$
a = \begin{cases} (1 - p_t)/\tau & L_t < 0 \\ 0 & L_t \ge 0 \end{cases},
\qquad
\Delta\mu = \mathrm{clip}_{\pm 3\sqrt{C^1_k + W^1_k/n}}(m - \mu_k),
$$

$$
\mu_k \mathrel{+}= a\,\Delta\mu, \qquad
c^1_k \mathrel{+}= a\,(\Delta\mu^2 - w^1_k/n - c^1_k), \qquad
w^1_k \mathrel{+}= a\,(\min(s_2, 9 W^1_k) - w^1_k) \;\;(\text{only if } n = 2).
$$

The variances are taken before the update, and the clip of $\Delta\mu$ and
the cap of $s_2$ keep a single odd phase from moving the model far.

Learning pauses:

* **while the belief is high:** the weight is $(1-p)/\tau$, so at
  $p = 0.11$ it is 89 %, at 0.93 only 7 %;
* **from a phase that looks more still than stirred** ($L \ge 0$): the
  model of stirred readings must not drift towards still readings, or a bar
  that sticks slowly more often would teach the monitor that still is
  normal.

### 4.7 Warm-up

A new model (after an activation without one, a change of the stirring
level, or Relearn) knows nothing about stirred readings. For its first
`WARM` = 20 learned cycles the bar is assumed to turn: no scoring, no filter,
4 readings per phase. Per kind the phase's mean and pair variance are
collected. At the end the stirred model starts at robust values, so that a
few odd cycles do not make it too wide:

$$
\mu_k = \mathrm{median}(m), \qquad
w^1_k = \mathrm{median}(s_2)/0.455, \qquad
c^1_k = \max\big((1.4826\,\mathrm{MAD}(m))^2 - w^1_k/2,\; 0\big),
$$

where 0.455 is the median of $\chi^2_1$, and $s_2$ only from phases with
exactly 2 readings of the kind.

**Warm-up guard.** A bar stuck from the start would otherwise be learned
as the normal state (run 8: M4 was stuck from the start and the monitor
learned it as "turning"). So a warm-up phase counts only if some reading
lies more than `VISIBLE` = 5 still SDs from the settled reference,
$|d| > 5\sqrt{W^0_k + C^0_k}$. A phase without one is not learned from; the
monitor wiggles at the next stirring phase, 1, 2.5, 4, 4, … s after 1, 2,
3, … such phases in a row, and the status says so; after ten 4 s wiggles
(12 such phases) it stops wiggling (section 5.2), without a warning: the
vortex may just not reach the optics. After 20 in a row the
wiggles stop and the status says that no vortex was seen: the bar may be
stuck, or the vortex not reach the optics at this level. `stirring_stuck`
stays low then: with nothing learned the monitor cannot tell the two apart
(test `stirring_monitor_stays_quiet_when_it_cannot_tell`). On the device
the warm-up wiggles freed M4 in each of runs 11–13, and all reactors armed
normally afterwards.

### 4.8 `detectable` and `armed`

Both are computed from the model after each scored phase. They tell the
user whether the monitor could notice a stuck bar at all.

**`detectable`** is the expected evidence $M$ of a stuck phase with 4
readings of each kind, unclipped, taking the model as true (`stuck_moments`,
closed form). Per kind, with $S_0 = W^0 + nC^0$, $S_1 = W^1 + nC^1$ and
$g = 1 - W^0/W^1$: under the still model $SS/W^0 \sim \chi^2_{n-1}$ and
$m\sqrt{n/S_0} = z \sim \mathcal N(0,1)$, so the evidence is

$$
\tfrac12\Big[(n-1)\ln\tfrac{W^1}{W^0} + \ln\tfrac{S_1}{S_0}\Big] - \tfrac{g}{2}\,\chi^2_{n-1} + a z^2 + b z + c,
\qquad a = -\tfrac12 + \tfrac{S_0}{2S_1},\; b = -\tfrac{\mu\sqrt{n S_0}}{S_1},\; c = \tfrac{n\mu^2}{2S_1},
$$

with mean
$M = \tfrac12[(n-1)\ln\tfrac{W^1}{W^0} + \ln\tfrac{S_1}{S_0}] - \tfrac{g(n-1)}{2} + a + c$
and variance $V = \tfrac{g^2(n-1)}{2} + 2a^2 + b^2$, summed over the kinds.
It is declared up to 99 (advanced, not recorded). Below 0.3 the status says
that the monitor cannot tell a stuck bar at this level.

**`armed`** is the probability that a bar stuck from now on is believed
stuck ($p > 0.9$) within `ARMED_CYCLES` = 3 cycles, the least possible
given the cap. A stuck phase's evidence is taken as $\mathcal N(M, V)$; its
clipped value $\mathrm{clip}_{\pm4.7}$ has mean $e_1$ and variance $w$
(5-point Gauss–Hermite). Three phases must lift the log-odds from
$\ln\varepsilon$ to $\mathrm{logit}\,0.9$:

$$
R = \ln 9 - \ln\varepsilon - 3\ln(1-\delta) \approx 13.7, \qquad
\text{armed} = \Phi\!\Big(\frac{3e_1 - R}{\sqrt{3w + 0.01}}\Big).
$$

Since $3 \cdot 4.7 = 14.1$ is barely above $R$, `armed` near 1 means that
nearly every stuck phase would give the full cap. `armed` is 0 while
learning and where the vortex misses the optics.

## 5. The response

Wiggles: short ones while the monitor is unsure, the longest every cycle
once it is sure. All pulses go through `stir_override`
while the monitor holds `stirring`; the chemostat only applies the level.
The cycle's stop, settled measurement and pumping go on as usual, only
later by the length of the hold.

### 5.1 Wiggle

After a scored phase that looked still ($L > 0$) with
$P_\text{SHAKE} = 5\cdot10^{-4} \le p \le P_\text{STUCK} = 0.9$, the monitor
plans a wiggle for the next stirring phase. Its effort grows linearly in
the log-odds from 1 s at $P_\text{SHAKE}$ to 4 s at $P_\text{STUCK}$:

$$
s = \mathrm{clip}_{[1,4]}\Big(1 + 3\,\frac{\mathrm{logit}\,p - \mathrm{logit}\,P_\text{SHAKE}}{\mathrm{logit}\,P_\text{STUCK} - \mathrm{logit}\,P_\text{SHAKE}}\Big)
\text{ seconds.}
$$

After one still phase that is about 1.25 s, after two about 2.7 s; the
third lifts $p$ above 0.9 (section 5.2). A turning bar keeps $p$ near $10^{-7}$, so a wiggle
needs a phase that really looked still.

At the next stirring start the monitor holds `stirring` and runs the wiggle
as trains of at most `TRAIN` = 1 s, `PAUSE` = 0.5 s apart with the stirrer
off (easier on the fan and its driver; user, 2026-12-17; until then up to
9 s in trains of up to 3 s back to back). The pauses count into the
wiggle's length (none after the last train), and a train needs at least
`MIN_TRAIN` = 0.3 s of it: a 4 s wiggle is 3 trains of 1 s; a 2.7 s one
2 trains of 1 s (2.5 s; the 0.2 s left are too short for a train); a 1.25 s
one 1. `wiggle_s` records the planned length.
Each train has one
on-time drawn log-uniformly between `ON_MIN` = 0.05 s and `ON_MAX` = 0.1 s,
pulses at 1.0 with off = on, and as many whole pulses as fit the train's
length (rounded down, so a wiggle never runs past its effort). Then the
override goes back to −1, and after `VORTEX_S` = 4 s the readings of
section 3 follow. The effort sets only how long a wiggle lasts, not its
pulses. On M4 (runs 11–21),
one-train wiggles with on-times below 0.1 s freed the bar 18 times out of 18,
those at 0.1–0.5 s 20 times out of 34; no pulse longer than 0.5 s did
better.

A false wiggle costs a second or two of pulses. On the device M4 was freed
by a single 1.65 s wiggle in 7 of 11 episodes (run 16).

Each wiggle updates three recorded controller variables: `wiggles` (a count since the
activation, so that every wiggle has a history row), `wiggle_s` (its length)
and `wiggle_on` (the pulse time of each train, to the ms).

### 5.2 Believed stuck

When $p > 0.9$ after a phase, the monitor logs the warning
`the stir bar is stuck: wiggling it every cycle` and starts every stirring
phase with a wiggle of `SHAKE_MAX` = 4 s (whatever the phase's evidence),
followed by the readings as usual. After `GIVE_UP` = 10 wiggles in a row at
4 s it gives up (user, 2026-12-17): the warning `the stir bar is stuck: 10
wiggles at full effort did not free it; giving up until it turns again
(please check it)`, the status `the stir bar is stuck: gave up wiggling
(please check it)`, and no more wiggles until a phase shows the vortex
(then the count starts over) or the monitor is activated again. Everything else stays as in the normal
case: the filter runs, the settled statistics are learned, and the stirred
model learns with the weight $(1-p)/\tau$, so hardly at all. Once a phase
shows the vortex, the belief falls below 0.9 (one phase with $L = -4.7$
takes 0.99 to about 0.5), the log says `the stir bar turns again`, and only
phases that look still lead to wiggles again.

There is no other freeing effort. A stuck mode that spent each stirring
phase on rounds of a pulse sweep (30 trains of 1 s, half-periods 0.02–0.1 s,
with checks in between) freed one 2-hour hard-stuck bar once (run 17), but
ran for 7.8 h on M4 in run 23 without freeing it. The user judged that it
does not help where wiggles do not, and dropped it (2026-12-16).

### 5.3 Holds and limits

* The monitor holds `stirring` for at most 30 s + the wiggle + 4 s
  (38 s with a 4 s wiggle). If the hold runs out (readings
  too slow), the stirrer stops anyway; the monitor judges what it has.
* Every pulse handler carries the phase number; a late one from an
  earlier phase is ignored. A reading is used only while one is pending
  in a stirring phase: a newer `measure` replaces a pending one, and a
  restart of the reactor process loses it, so a stale result can only come
  when none is pending.
* At a switch-on and after a restart (`lifecycle("started")`) the monitor
  starts with no phase in progress and the override at −1, and a phase
  without a wiggle sets the override to −1 as well: a value left from a
  pulse is never applied.
* *Relearn* in the middle of a stirring phase ends the phase (and its hold)
  before it forgets the model.
* Deactivating the monitor resets the override to −1 (it owns it), and the
  chemostat ignores the override without a hold.

### 5.4 The HAL spin-up stays in the HAL

The HAL runs the legacy spin-up whenever the stirrer goes from 0 to a
level $t$ ([hal.md 4.3](hal.md#43-stirrer-spin-up)): 1.0 for 1.5 s, then
0.5 and 0.7 for 0.75 s each if $t > 0.8$, then $t$; about 3 s to 0.9. Every
pulse starts from 0, so every pulse starts a spin-up, cut short by the
next off. Pulses are at 1.0, and the spin-up's first step is 1.0 for
1.5 s, so a pulse up to 1.5 s long is exactly what it would be without the
spin-up (the user: no bypass, every freeing pulse goes to 1.0 anyway). All
pulses now are at most 0.1 s, so none reaches the spin-up's later steps.

Ending a train on a pulse instead of an off does not avoid the spin-up at
the return to the stirring level. The last pulse started a spin-up; a new
level during a spin-up only replaces its target, so the sequence still
runs 1.0 → 0.5 → 0.7 → 0.9 from the start of that pulse. Ending on an off
gives the same 3 s from the return. `VORTEX_S` = 4 s covers either.

Bypassing the spin-up would need a HAL interface for "set the level without
spin-up", which every other script could then misuse; it is not worth it
for freeing. It matters again for "stir slowly instead of stopping"
(section 8).

## 6. Evidence from the device

All in water, 20 ml, at stirring level 0.9, on reactors M0, M3, M4 and M7.
Details and more in
[measurements/stuck-stirrer/README.md](measurements/stuck-stirrer/README.md).

* **A stuck bar does not move at all** (the user, from many observations
  with the legacy software). Its readings equal those with the stirrer off:
  M4's LED C ratio ln(stirred/settled) is about 2.8 when turning and
  0.000–0.002 when stuck; its OD about 23 000 stuck, 800–7600 turning. A
  test that leaves the stirrer off is therefore a faithful stand-in.
* **At the legacy default 0.5 nothing tells a stuck bar from a turning
  one** with 20 ml: the vortex does not reach the optics. Stuck-prone
  experiments stir at 0.9 (user). Run 3 (full vials) showed a band of
  levels with OD scatter and smoother readings above it; run 4 chose LED C
  in the `CLEAR` band, which sees the vortex by its reflection one level
  earlier than the laser, and has no light below 460 nm (shorter
  wavelengths may be mutagenic).
* **The LED decides every phase on its own** on all four reactors (run 16).
  The OD alone decides on M3, M4 and M7 too, but on M0 it carries nothing
  ($\Lambda_\text{OD} = 0$ in all 256 turning phases). That is why both
  kinds are measured and the model is learned per reactor.
* **Run 10 (joint scoring):** 0 of 211 turning phases had evidence $> 0$;
  simulated stuck bars were believed after 4 cycles.
* **M4 sticks often:** every 10–30 minutes in run 16; 20 wiggles in 3.5 h
  (16 s/h), 4 episodes of stuck mode. M0 had no wiggle, M3 2 and M7 1;
  the still phases examined were real (both kinds agreeing), not noisy
  turning phases. Three of the four stuck
  mode episodes ended after 1, 4 and 5 rounds (up to 60 s). The fourth
  lasted over 80 minutes: neither random trains nor manual attempts
  (2 s and 0.5 s pulses, 10 s at 1.0, 8 s at 0.3) freed it.
* **The pulse sweep freed a 2-hour hard-stuck bar** (run 17, M4): trains of
  2 s at 1.0, half-period log-uniform from 0.02 s up. The trains at
  0.053–0.060 s (8.3–9.4 Hz, 50 s in all) freed it, after 0.020–0.053 s had
  not. One case only; it may also have been the shaking accumulated.
* **Most releases followed pulses of 0.05–0.1 s** (0.05 s in several
  unstick runs, 0.055 s in the sweep, short wiggles in run 16). A few
  followed longer ones (0.25 s once, a 2 s train once, both on M4 on
  2026-12-14). Steady spin-ups never did (0 of 4, plus 4 plain restarts
  at 0.9).
* **Pulse timing** through `stir_override` (run 11, 102 segments): median
  +0.4 ms, 90 % within ±12 ms, at the chemostat's writes; 0.05 s pulses come
  out at 48–56 ms.

The stirrer is a 2-wire fan with its own commutation IC and, presumably,
lock protection that switches a stalled fan off for seconds
([hardware.md 4.4](hardware.md#44-stirrer)). Short pulses with gaps may
always get a full start and turn the field slowly enough for the bar to
catch; that would explain why short trains work. Not verified.

## 7. Parameters

| Constant | Value | Reason |
|---|---|---|
| `LED` | `LEDC` | 500 nm, nothing below 460 nm; responds strongly to the vortex (run 4) |
| `LED_LEVEL` | 0.1 | legacy default LED level |
| `LED_GAIN` | 9 (256×) | about 3000 counts settled in water, room for the vortex's rise |
| `GAP_S` | 0.5 s | between readings: room for other scripts' measurements |
| `MIN_READS` | 4 | 2 per kind: the model learns from these (user) |
| `MAX_READS` | 8 | a stuck bar gets all; about 12 s |
| `HOLD_S` | 30 s | the longest hold of `stirring` for readings |
| `VORTEX_S` | 4 s | after pulses: HAL spin-up (about 3 s to 0.9) and the vortex forming |
| `WARM` | 20 cycles | warm-up, robust start of the stirred model; also the number of still warm-up phases before "no vortex seen" |
| `TAU` | 50 cycles | forgetting of all running means |
| `EPS` ($\varepsilon$) | $10^{-5}$ | P(turning → stuck) per cycle; sets the false-alarm rate |
| `DELTA` ($\delta$) | 0.01 | P(stuck → turning) per cycle |
| `CLIP` | 4.7 nats | 3 still phases to $p > 0.9$, never 2 |
| `STOP` | 4 nats | readings stop at $\Lambda \le -4$ ($e^4 \approx 55$:1) |
| `WINS` | 3 | winsorising at 3 SD in learning |
| `FLOOR0` | $o$: 0.003, $c$: 0.005 | least SD of a still reading (log); $c$ covers the +0.002 offset between two LED shots |
| `VISIBLE` | 5 SD | warm-up guard: a phase counts only with a reading this far from the reference |
| `P_SHAKE` | $5\cdot10^{-4}$ | wiggle from here (one still phase lifts $p$ to about $10^{-3}$) |
| `SHAKE_MIN`, `SHAKE_MAX` | 1 s, 4 s | wiggle effort range, pauses included (4 s: 3 trains; user) |
| `SHAKE_STEP` | 1.5 s | wiggle growth per still warm-up phase (1, 2.5, 4 s) |
| `TRAIN` | 1 s | longest wiggle train |
| `MIN_TRAIN` | 0.3 s | shortest train: less left of the wiggle, no further train |
| `PAUSE` | 0.5 s | stirrer off between two trains (easier on the fan and its driver; part of the wiggle's length) |
| `ON_MIN`, `ON_MAX` | 0.05 s, 0.1 s | wiggle on-times; short pulses freed M4 most often (18/18 below 0.1 s) |
| `P_STUCK` | 0.9 | believed stuck above this: a 4 s wiggle every cycle, and a warning |
| `GIVE_UP` | 10 | 4 s wiggles in a row, then none until the bar turns (and a warning) |
| `ARMED_CYCLES` | 3 | `armed` asks for detection within the least possible number of cycles |

## 8. Open points

* **Idle stirring level.** `chemostat.stir_idle` (default 0, legacy) lets
  the stirrer slow down instead of stopping, so a bar does not start from
  rest. Open: which level to use (the lowest at which a bar reliably keeps
  turning differs between reactors), adjusting it automatically
  ([plan.md](measurements/stuck-stirrer/plan.md), item 4), and the spin-up,
  which the HAL runs only from 0, so a bar that stopped at the idle level
  gets the stirring level without one.
* **PWM frequency changes as a last resort** for a bar that the wiggles
  do not free. The PCA9685's frequency is one setting for the whole
  reactor board (LEDs, UV, heater, stirrer); it needs a HAL change and the
  user's sign-off. A diagnostic sweep (`chibio-hal-diag pwm-sweep`, run 22)
  did not free a hard-stuck bar; it was left out of master (user,
  2026-12-17) and is in the history of the `stirring-monitor` branch
  (commit 7bdc0ec).
* **Thread priorities** for short pulses: each pulse passes two script
  threads and the HAL on a single core
  ([todos.md](todos.md), "Timing of short actuator pulses"). Run 11
  measured ±12 ms (90 %) and judged it not urgent for pulses of 50 ms or
  more.
* **Giving up raises no alert** beyond the warning and the status; whether
  it should is open.
* **A bar stuck through the whole warm-up** leaves the monitor saying "no
  vortex seen"; it should ask the user to look at the bar (plan.md, item
  4).
