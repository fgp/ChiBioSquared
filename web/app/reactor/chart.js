// A uPlot line chart over rows [{t (h), values}], with series
// given as {name: variable name, label, color}.

import { html, useRef, useEffect, useMemo, useState } from '../lib.js';
import { num } from '../format.js';
import uPlot from 'uplot';

export const COLORS = ['#2c6e8f', '#c2571a', '#2f8f46', '#8a4fb0', '#b3261e', '#6b7783'];

/** Adds the names of the variables that have data in `rows` to `seen`. */
export function noteSeen(seen, rows) {
  for (const r of rows) {
    for (const n in r.values) if (typeof r.values[n] === 'number') seen.add(n);
  }
}

/** The charts of the variables `metas`, one per value of the key `plot`:
 *  [{title, unit, range, series}], `range` the union of the variables'
 *  declared `range`s (the y range shown at least). First those with a
 *  variable of the overview. */
export function chartsOf(metas) {
  const charts = new Map();
  for (const m of metas) {
    if (!m.plot) continue;
    let c = charts.get(m.plot);
    if (!c) charts.set(m.plot, (c = { title: m.plot, unit: '', first: false, series: [] }));
    c.unit ||= m.unit || '';
    c.first ||= m.overview;
    if (m.range) c.range = c.range ? [Math.min(c.range[0], m.range[0]), Math.max(c.range[1], m.range[1])] : m.range;
    c.series.push({ name: m.name, label: m.label || m.name, color: COLORS[c.series.length % COLORS.length] });
  }
  return [...charts.values()].sort((a, b) => !!b.first - !!a.first || a.title.localeCompare(b.title));
}

function toData(series, rows) {
  const xs = rows.map((r) => r.t);
  return [xs, ...series.map((s) => rows.map((r) => {
    const v = r.values[s.name];
    return typeof v === 'number' && Number.isFinite(v) ? v : null;
  }))];
}

const short = (v) => num(v, Math.abs(v) >= 10 ? 2 : 3);

/** The index nearest to `idx` (in x) at which series `si` has a value. */
function nearestValue(u, si, idx) {
  const xs = u.data[0], ys = u.data[si], x = xs[idx];
  let a = idx, b = idx;
  while (a >= 0 && ys[a] == null) a--;
  while (b < xs.length && ys[b] == null) b++;
  if (a < 0) return b < xs.length ? b : null;
  return b < xs.length && xs[b] - x < x - xs[a] ? b : a;
}

export function Chart({ title, unit, range, series, rows, height = 220, xRange, onZoom }) {
  const el = useRef();
  const plot = useRef();
  const key = series.map((s) => s.name).join('|');
  const data = useMemo(() => toData(series, rows), [key, rows]);
  const dataRef = useRef(data);
  dataRef.current = data;
  const xr = useRef(xRange);
  xr.current = xRange;
  const [ylo, yhi] = range || [];
  const zoomCb = useRef(onZoom);
  zoomCb.current = onZoom;
  const [hover, setHover] = useState(null); // {t, values} at the pointer

  useEffect(() => {
    const box = el.current;
    if (!box) return;
    const opts = {
      width: Math.max(box.clientWidth, 200),
      height,
      scales: {
        x: { time: false, range: (u, mn, mx) => (xr.current ? xr.current : [mn, mx]) },
        // A declared range is shown at least; values outside widen it.
        ...(range && { y: { range: (u, mn, mx) => [
          mn == null ? ylo : Math.min(ylo, mn), mx == null ? yhi : Math.max(yhi, mx)] } }),
      },
      // Titles only: live values would move them (they are shown below).
      legend: { live: false },
      cursor: {
        drag: { x: true, y: false, setScale: false },
        dataIdx: (u, si, idx) => (si === 0 || idx == null ? idx : nearestValue(u, si, idx)),
      },
      axes: [
        { label: 'experiment time (h)', stroke: '#687684', grid: { stroke: '#eceff2' } },
        { label: unit, stroke: '#687684', grid: { stroke: '#eceff2' }, size: 56 },
      ],
      series: [
        {},
        ...series.map((s) => ({
          label: s.label, stroke: s.color, width: 2, spanGaps: true, points: { show: false },
        })),
      ],
      hooks: {
        setCursor: [(u) => {
          const { left, idx, idxs } = u.cursor;
          if (left < 0 || idx == null) { setHover(null); return; }
          setHover({
            t: u.posToVal(left, 'x'),
            values: u.data.slice(1).map((ys, i) => (idxs[i + 1] == null ? null : ys[idxs[i + 1]])),
          });
        }],
        setSelect: [(u) => {
          if (u.select.width < 5) return;
          const a = u.posToVal(u.select.left, 'x');
          const b = u.posToVal(u.select.left + u.select.width, 'x');
          u.setSelect({ left: 0, top: 0, width: 0, height: 0 }, false);
          if (zoomCb.current && b > a) zoomCb.current(a, b);
        }],
      },
    };
    const u = new uPlot(opts, dataRef.current, box);
    plot.current = u;
    const ro = new ResizeObserver(() => {
      const w = Math.max(box.clientWidth, 200);
      if (w !== u.width) u.setSize({ width: w, height });
    });
    ro.observe(box);
    return () => { ro.disconnect(); u.destroy(); plot.current = null; };
  }, [key, unit, height, ylo, yhi]);

  const lo = xRange ? xRange[0] : null;
  const hi = xRange ? xRange[1] : null;
  useEffect(() => {
    const u = plot.current;
    if (!u) return;
    u.setData(data, lo == null);
    if (lo != null) u.setScale('x', { min: lo, max: hi });
  }, [data, lo, hi, key]);

  const empty = data.slice(1).every((ys) => ys.every((v) => v == null));
  return html`<section class="card rp-chart">
    <header><h3>${title}</h3>${empty && html`<span class="muted">No data in this range</span>`}</header>
    <div class="card-body">
      <div ref=${el} class="rp-chart-box"></div>
      <div class="rp-readout muted" style=${{ visibility: hover ? 'visible' : 'hidden' }}>
        <span>at <b>${hover ? `${num(hover.t, 3)} h` : ''}</b></span>
        ${series.map((s, i) => html`<span key=${s.name}>${s.label} <b style=${{ color: s.color }}>${hover ? short(hover.values[i]) : ''}</b></span>`)}
      </div>
    </div>
  </section>`;
}
