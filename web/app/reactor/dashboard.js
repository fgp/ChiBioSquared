// Dashboard tab: key values and live charts.

import { html, useState, useEffect, useMemo, useRef } from '../lib.js';
import { get, describe } from '../api.js';
import { Metric, VarMetric, Banner, useTicker } from '../ui.js';
import { experiment, val, overviewVars, tExpNow } from '../store.js';
import { num, duration } from '../format.js';
import { ScriptBadge, stalledText } from '../states.js';
import { href } from '../main.js';
import { useLibrary } from './setup.js';
import { Chart, noteSeen, chartsOf } from './chart.js';

const RANGES = [['1h', 'Last hour', 3600], ['6h', 'Last 6 h', 6 * 3600], ['24h', 'Last 24 h', 24 * 3600], ['all', 'Whole run', Infinity]];

/** Rows (t in hours): the history's bucket means, then the live updates
 *  of the current experiment (`expId`) after its `last_seq`. */
function buildRows(hist, updates, expId, names, from, to) {
  const byT = new Map();
  for (const s of hist.series) {
    for (const p of s.points) {
      let row = byT.get(p.t_exp);
      if (!row) byT.set(p.t_exp, (row = { t: p.t_exp / 3600, values: {} }));
      row.values[s.name] = p.mean;
    }
  }
  const rows = [...byT.values()].sort((x, y) => x.t - y.t);
  const want = new Set(names);
  let row = null;
  for (const u of updates) {
    if (u.experiment !== expId || u.seq <= hist.last_seq || !want.has(u.name) || typeof u.value !== 'number') continue;
    if (u.t_exp < from || u.t_exp > to) continue;
    // Values recorded together (one sample record) share a row.
    if (!row || row.seq !== u.seq) rows.push((row = { t: u.t_exp / 3600, values: {}, seq: u.seq }));
    row.values[u.name] = u.value;
  }
  // (Live rows may come out of time order, store.js: drawn ordered by time.)
  return rows.sort((x, y) => x.t - y.t);
}

/** Current value of an exported variable (no fallback to records). */
function latest(r, name) {
  const v = val(r, name);
  return typeof v === 'number' ? v : undefined;
}

/** The attached scripts with their state; each links to its controller tab. */
function ControllerStates({ r }) {
  const { lib } = useLibrary(r); // titles; the script name until loaded
  const scripts = r.status?.joined ? r.status.scripts || [] : [];
  if (!scripts.length) return null;
  const title = (s) => lib?.find((l) => l.name === s.name)?.title || s.name;
  const failed = scripts.filter((s) => s.last_error);
  return html`<section class="card rp-ctl"><div class="card-body">
      <a class="muted rp-ctl-head" href=${href('reactor', r.id, 'controllers')}>Controllers</a>
      ${scripts.map((s) => html`<a key=${s.name} class="rp-ctl-item" href=${href('reactor', r.id, 'controllers', s.name)}>
        <span>${title(s)}</span><${ScriptBadge} s=${s} /></a>`)}
    </div></section>
    ${failed.map((s) => html`<${Banner} key=${s.name} tone="warn"><b>${title(s)}</b>: the last run failed: ${s.last_error.message}<//>`)}
    ${scripts.filter((s) => s.stalled).map((s) => html`<${Banner} key=${'stalled ' + s.name} tone="bad"><b>${title(s)}</b>: stalled (${stalledText(s.stalled)})<//>`)}`;
}

export function Dashboard({ r }) {
  useTicker(1000);
  const exp = experiment.value;
  const expKey = exp?.id ?? '';
  const [rangeKey, setRangeKey] = useState('6h');
  const [zoom, setZoom] = useState(null); // [from, to] in s, or null
  const [hist, setHist] = useState(null); // HistoryRange + {from, to, follow, key}
  const [err, setErr] = useState(null);
  const width = useRef(800);
  const t = tExpNow(r);
  const spec = RANGES.find((x) => x[0] === rangeKey);

  // The variables with the key `plot`; they change with the attached scripts.
  const all = chartsOf(Object.values(r.vars || {}).map((v) => v.meta));
  const names = all.flatMap((c) => c.series.map((s) => s.name));
  const namesKey = names.join(',');

  // The visible window (s). Following = it ends at "now".
  const follow = !zoom;
  const to = zoom ? zoom[1] : (t ?? 0);
  const from = zoom ? zoom[0] : Math.max(0, to - spec[2]);
  const span = Math.max(to - from, spec[2] === Infinity ? 600 : spec[2]);

  // What the loaded data covers; reload when the window changes, or when a
  // following window has slid by more than 5 %.
  const loaded = hist && !hist.error ? hist : null;
  const stale = follow
    ? !loaded || loaded.follow !== true || loaded.key !== rangeKey || from - loaded.from > 0.05 * span || to - loaded.to > 0.05 * span
    : !loaded || loaded.from !== from || loaded.to !== to;
  // A new updates epoch: the live values restarted, reload the history.
  const reqKey = `${r.id}|${expKey}|${rangeKey}|${zoom ? zoom.join(',') : ''}|${r.updatesEpoch}|${namesKey}`;
  const lastReq = useRef('');
  const pending = useRef(0);
  const windowRef = useRef();
  windowRef.current = { from, to, follow };
  const needLoad = lastReq.current !== reqKey || (follow && loaded && stale);

  useEffect(() => {
    if (!needLoad || !namesKey) return;
    const w = windowRef.current;
    lastReq.current = reqKey;
    const id = ++pending.current;
    // A little more than the window, so that the lines run to its edges.
    const pad = Math.max(0.05 * (w.to - w.from), 120);
    const lo = Math.max(0, w.from - pad), hi = w.to + pad;
    const pts = Math.min(1000, Math.max(100, Math.round(width.current)));
    // Following: no `to`, the backend answers up to its newest value.
    const q = `/experiments/current/history?device=${encodeURIComponent(r.id)}&names=${namesKey}&from=${lo}${w.follow ? '' : `&to=${hi}`}&points=${pts}`;
    if (!exp) { setErr(null); setHist({ error: true, series: [], last_seq: 0 }); return; }
    get(q)
      .then((h) => { if (id === pending.current) { setErr(null); setHist({ ...h, from: w.from, to: w.to, lo, hi, follow: w.follow, key: rangeKey }); } })
      .catch((e) => { if (id === pending.current) { setErr(describe(e)); setHist({ error: true, series: [], last_seq: 0 }); } });
  }, [needLoad, reqKey]);

  const rows = useMemo(() => {
    if (!hist || hist.error) return [];
    return buildRows(hist, r.updates, exp?.id, names, hist.lo, follow ? Infinity : hist.hi);
  }, [hist, r.updates, exp?.id, namesKey]);
  const xRange = useMemo(() => [from / 3600, to / 3600], [Math.round(from), Math.round(to)]);
  // A chart that had data stays when the window moves to where it has none.
  const seen = useRef({});
  const seenKey = `${r.id}|${expKey}`;
  if (seen.current.key !== seenKey) seen.current = { key: seenKey, names: new Set() };
  noteSeen(seen.current.names, rows);
  const charts = all.map((c) => ({ ...c, series: c.series.filter((s) => seen.current.names.has(s.name)) })).filter((c) => c.series.length);
  const onZoom = (a, b) => { if (b - a > 1 / 3600) setZoom([a * 3600, b * 3600]); };

  const ti = latest(r, 'hw.temp.internal');
  const te = latest(r, 'hw.temp.external');
  const stir = val(r, 'hw.stir.level');
  const shown = overviewVars(r);
  const texts = shown.filter((m) => m.type === 'string'); // status lines, below the values

  return html`
    <div class="rp-metrics card"><div class="card-body"><div class="row">
      ${shown.filter((m) => m.type !== 'string').map((m) => html`<${VarMetric} key=${m.name} m=${m} value=${val(r, m.name)} />`)}
      <${Metric} label="Internal" value=${num(ti, 2)} unit="°C" />
      <${Metric} label="External" value=${num(te, 2)} unit="°C" />
      <${Metric} label="Stirring" value=${num(stir, 2)} />
      <${Metric} label="Experiment time" value=${t == null ? '–' : duration(t)} />
    </div>
    ${texts.length > 0 && html`<div class="rp-texts">${texts.map((m) => html`<${VarMetric} key=${m.name} m=${m} value=${val(r, m.name)} />`)}</div>`}
    </div></div>
    <${ControllerStates} r=${r} />
    <div class="row rp-range">
      ${RANGES.map(([k, label]) => html`<button key=${k} class=${'btn' + (k === rangeKey ? ' primary' : '')} onClick=${() => { setRangeKey(k); setZoom(null); }}>${label}</button>`)}
      ${zoom && html`<button class="btn" onClick=${() => setZoom(null)}>Reset zoom</button>`}
      <span class="muted">${zoom ? 'Zoomed: ' : ''}${duration(from)} – ${duration(to)}${follow ? ' (following)' : ''}. Drag on a chart to zoom.</span>
    </div>
    ${err && html`<${Banner} tone="warn">History not available: ${err}<//>`}
    ${hist === null && html`<p class="muted">Loading history…</p>`}
    ${hist !== null && !charts.length && html`<p class="muted">No recorded data in this range. Charts appear when the reactor has recorded samples.</p>`}
    <div class="rp-charts" ref=${(el) => { if (el && el.clientWidth) width.current = el.clientWidth / 2; }}>
      ${charts.map((c) => html`<${Chart} key=${c.title} title=${c.title} unit=${c.unit} range=${c.range} series=${c.series} rows=${rows} xRange=${xRange} onZoom=${onZoom} />`)}
    </div>`;
}
