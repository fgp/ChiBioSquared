// Manual tab: outputs (stirring, pumps, LEDs) and measurements.
// No heater, UV or laser controls (decided). In sections, listed on the left under
// the reactors (`ManualTabs`, placed by pages/reactor.js; the selected one is in
// the URL: #/reactor/<id>/manual/<section>).

import { html, useState, useEffect } from '../lib.js';
import { api, put, post, describe } from '../api.js';
import { Action, Badge, Card, KV, toast, useDraft } from '../ui.js';
import { val, manualSession, manualHeld } from '../store.js';
import { num } from '../format.js';
import { href } from '../main.js';

const LEDS = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i'];

// Raw variables are written through this page's manual session.
const sess = () => {
  const s = manualSession.value;
  if (!s) throw new Error('No manual session: the live connection is not up');
  return s;
};
export const setVar = (id, name, value) =>
  put(`/reactors/${encodeURIComponent(id)}/manual/${name}`, { session: sess(), value });
const release = (id, ns) =>
  post(`/reactors/${encodeURIComponent(id)}/release/${ns}`, { session: sess() });

// --- helpers ------------------------------------------------------------------

const owner = (r, name) => r.vars?.[name]?.meta?.owner ?? 'none';
const scriptOf = (o) => (o.startsWith('script:') ? o.slice(7) : null);
const isMine = (o) => o.startsWith('manual:') && o === `manual:${manualSession.value}`;
const isOther = (o) => o.startsWith('manual:') && !isMine(o);

function Owner({ o }) {
  const s = scriptOf(o);
  if (s) return html`<${Badge} tone="info">controlled by ${s}<//>`;
  if (isMine(o)) return html`<${Badge} tone="warn">manual (this page)<//>`;
  if (isOther(o)) return html`<${Badge} tone="info">manual (another page)<//>`;
  return html`<${Badge} tone="off">free<//>`;
}

function ReleaseButton({ r, ns, o }) {
  if (!isMine(o)) return null;
  return html`<${Action} small run=${() => release(r.id, ns)} title="Give it back (safe state)">Release<//>`;
}

/** A level (0 … the variable's max) typed into a number field: written on
 *  Enter or when the field loses focus. */
function LevelInput({ r, name, disabled }) {
  const v = val(r, name);
  const dr = useDraft(v);
  const max = r.vars?.[name]?.meta?.max ?? 1;
  const commit = async (e) => {
    const raw = e.target.value;
    const x = Number(raw);
    if (raw === '' || !Number.isFinite(x) || x === v) { dr.reset(); return; }
    try { dr.sent((await setVar(r.id, name, x)).value); } catch (err) { toast(describe(err), 'error'); dr.reset(); }
  };
  return html`<input type="number" class="rp-level" min="0" max=${max} step="0.01" disabled=${disabled}
    value=${dr.text ?? (v == null ? '' : String(v))} onInput=${(e) => dr.edit(e.target.value)} onChange=${commit}
    onKeyDown=${(e) => e.key === 'Enter' && e.target.blur()} />`;
}

// --- stirring ------------------------------------------------------------------

/** Off, a level field and On. On (and Enter in the field) writes the level in
 *  the field; the field follows the stirrer's level while it is on. */
function Stirring({ r }) {
  const name = 'hw.stir.level';
  const o = owner(r, name);
  const locked = scriptOf(o) !== null || !manualSession.value;
  const v = val(r, name);
  const max = r.vars?.[name]?.meta?.max ?? 1;
  const [text, setText] = useState('0.5');
  useEffect(() => { if (v > 0) setText(String(v)); }, [v]);
  const level = Number(text);
  const valid = text !== '' && Number.isFinite(level) && level > 0 && level <= max;
  const write = (x) => setVar(r.id, name, x);
  const start = async () => {
    if (!valid) throw new Error(`Enter a level above 0, at most ${max}.`);
    return write(level);
  };
  return html`<div class="rp-out">
    <div class="rp-out-head"><strong>Stirring</strong> <${Owner} o=${o} /> <span class="rp-val">${num(v, 2)}</span>
      <${ReleaseButton} r=${r} ns="stir" o=${o} /></div>
    <div class="row">
      <${Action} kind=${v > 0 ? '' : 'primary'} disabled=${locked} run=${() => write(0)}>Off<//>
      <label class="rp-secs">Level <input type="number" class="rp-level" min="0.01" max=${max} step="0.01" disabled=${locked}
        value=${text} onInput=${(e) => setText(e.target.value)}
        onKeyDown=${(e) => { if (e.key === 'Enter') start().catch((err) => toast(describe(err), 'error')); }} /></label>
      <${Action} kind=${v > 0 ? 'primary' : ''} disabled=${locked || !valid} run=${start}>On<//>
    </div>
    <div class="muted">Normal use is 0.5; the stirrer spins up first.</div>
    ${scriptOf(o) && html`<div class="muted">Controlled by ${scriptOf(o)}: switch it off on the Controllers tab first.</div>`}
  </div>`;
}

// --- pumps ---------------------------------------------------------------------

/** Plain on/off (decided: no timed runs). If this browser goes away, the
 *  backend's manual-session expiry switches the pump off. */
function Pump({ r, n, label }) {
  const ns = `pump${n}`;
  const name = `hw.${ns}.dir`;
  const o = owner(r, name);
  const locked = scriptOf(o) !== null || !manualSession.value;
  const v = val(r, name);
  const dir = v > 0 ? 'forward' : v < 0 ? 'reverse' : 'stopped';
  const set = (x) => () => setVar(r.id, name, x);
  return html`<div class="rp-out">
    <div class="rp-out-head"><strong>${label || `Pump ${n}`}</strong> <${Owner} o=${o} />
      <span class="rp-val">${dir}</span>${v !== 0 && v != null && html` <${Badge} tone="warn">running<//>`}
      <${ReleaseButton} r=${r} ns=${ns} o=${o} /></div>
    <div class="row">
      <${Action} kind=${v === 1 ? 'primary' : ''} disabled=${locked} run=${set(1)}>Forward<//>
      <${Action} kind=${v === -1 ? 'primary' : ''} disabled=${locked} run=${set(-1)}>Reverse<//>
      <${Action} kind="danger" disabled=${locked} run=${set(0)}>Stop<//>
    </div>
  </div>`;
}

// --- LEDs ----------------------------------------------------------------------

function Led({ r, id, label }) {
  const name = `hw.${id}.level`;
  if (!r.vars[name]) return null;
  const o = owner(r, name);
  const locked = scriptOf(o) !== null || !manualSession.value;
  const v = val(r, name);
  return html`<div class="rp-led">
    <div class="rp-out-head"><strong>${label}</strong> <span class="rp-val">${num(v, 2)}</span><${Owner} o=${o} />
      <${ReleaseButton} r=${r} ns=${id} o=${o} /></div>
    <${LevelInput} r=${r} name=${name} disabled=${locked} />
  </div>`;
}

// --- all off -------------------------------------------------------------------

function manualNamespaces(r) {
  const set = new Set();
  for (const [name, v] of Object.entries(r.vars || {})) {
    if (v.meta.kind === 'raw' && isMine(v.meta.owner)) set.add(name.split('.')[1]);
  }
  for (const n of manualHeld.value[r.id]?.held || []) set.add(n);
  return [...set];
}

function AllOff({ r }) {
  const ns = manualNamespaces(r);
  return html`<${Action} kind="danger" disabled=${!ns.length} title="Release everything controlled manually"
    run=${async () => {
      const failed = [];
      for (const n of ns) { try { await release(r.id, n); } catch (e) { failed.push(`${n}: ${describe(e)}`); } }
      if (failed.length) throw new Error(failed.join('; '));
    }} done="All manual outputs released">All off${ns.length ? ` (${ns.length})` : ''}<//>`;
}

// --- measurements ----------------------------------------------------------------

const BANDS = ['nm410', 'nm440', 'nm470', 'nm510', 'nm550', 'nm583', 'nm620', 'nm670', 'CLEAR'];
const FP_BANDS = [...BANDS, 'OFF'];

const measure = (id, body) => api('POST', `/reactors/${encodeURIComponent(id)}/measure`, body);

function Result({ children }) { return html`<div class="rp-result">${children}</div>`; }

function Temperatures({ r }) {
  const [res, setRes] = useState(null);
  const t = res?.temperatures;
  return html`<div class="rp-meas">
    <${Action} run=${async () => setRes(await measure(r.id, { kind: 'temperatures' }))}>Temperatures<//>
    ${t && html`<${Result}><${KV} rows=${[['IR (culture)', `${num(t.ir)} °C${t.ir_glitch ? ' (glitch filtered)' : ''}`], ['Internal', `${num(t.internal)} °C`], ['External', `${num(t.external)} °C`]]} /><//>`}
  </div>`;
}

function Od({ r }) {
  const [res, setRes] = useState(null);
  return html`<div class="rp-meas">
    <${Action} run=${async () => setRes(await measure(r.id, { kind: 'od' }))}>Measure OD<//>
    ${res && html`<${Result}><${KV} rows=${[['Raw', num(res.raw, 1)]]} /><//>`}
  </div>`;
}

function Spectrum({ r }) {
  const [gain, setGain] = useState(1);
  const [steps, setSteps] = useState(255);
  const [res, setRes] = useState(null);
  const s = res?.spectrum;
  const max = s ? Math.max(1, ...s.readings.map((x) => x.counts)) : 1;
  return html`<div class="rp-meas">
    <div class="row">
      <label class="rp-secs">Gain <select value=${gain} onChange=${(e) => setGain(+e.target.value)}>
        ${[...Array(11).keys()].map((g) => html`<option value=${g}>${g}</option>`)}</select></label>
      <label class="rp-secs">Steps <input type="number" min="0" max="255" value=${steps} onInput=${(e) => setSteps(Math.min(255, Math.max(0, +e.target.value || 0)))} /></label>
      <${Action} run=${async () => setRes(await measure(r.id, { kind: 'spectrum', request: { bands: BANDS, gain, steps } }))}>Measure spectrum<//>
    </div>
    ${s && html`<${Result}>
      ${s.saturated && html`<${Badge} tone="warn">saturated: lower the gain<//>`}
      <div class="rp-bars">${s.readings.map((x) => html`<div class="rp-bar" title=${`${x.band}: ${x.counts}`}>
        <div class="rp-bar-fill" style=${{ height: `${(100 * x.counts) / max}%` }}></div>
        <div class="rp-bar-n">${x.counts}</div><div class="rp-bar-l">${x.band.replace('nm', '')}</div></div>`)}</div>
      <div class="muted">Counts at gain ${s.gain}, ${s.steps} steps, no illumination.</div><//>`}
  </div>`;
}

function Fp({ r }) {
  const [led, setLed] = useState('LEDD');
  const [b1, setB1] = useState('CLEAR');
  const [b2, setB2] = useState('nm510');
  const [b3, setB3] = useState('OFF');
  const [gain, setGain] = useState(1);
  const [res, setRes] = useState(null);
  const bands = [b1, b2, b3].filter((b) => b !== 'OFF');
  const sel = (v, set, opts) => html`<select value=${v} onChange=${(e) => set(e.target.value)}>${opts.map((o) => html`<option value=${o}>${o}</option>`)}</select>`;
  return html`<div class="rp-meas">
    <div class="row">
      <label class="rp-secs">LED ${sel(led, setLed, LEDS.map((l) => 'LED' + l.toUpperCase()))}</label>
      <label class="rp-secs">Band 1 ${sel(b1, setB1, BANDS)}</label>
      <label class="rp-secs">Band 2 ${sel(b2, setB2, FP_BANDS)}</label>
      <label class="rp-secs">Band 3 ${sel(b3, setB3, FP_BANDS)}</label>
      <label class="rp-secs">Gain <select value=${gain} onChange=${(e) => setGain(+e.target.value)}>
        ${[...Array(11).keys()].map((g) => html`<option value=${g}>${g}</option>`)}</select></label>
      <${Action} run=${async () => { const m = await measure(r.id, { kind: 'fp', led, bands, gain }); setRes({ bands, counts: m.counts }); }}>Measure FP<//>
    </div>
    <div class="muted">Switches the LED on briefly (level 0.1).</div>
    ${res && html`<${Result}><${KV} rows=${res.bands.map((b, i) => [`${b} (counts)`, num(res.counts[i], 0)])} /><//>`}
  </div>`;
}

// --- tab ---------------------------------------------------------------------------

const on = (r, ...names) => names.some((n) => Math.abs(val(r, `hw.${n}`) || 0) > 0);

/** The sections: key, title, and whether one of its outputs is on. */
const SECTIONS = [
  ['fill', 'Fill & clean', (r) => on(r, 'stir.level', 'pump1.dir', 'pump2.dir')],
  ['pumps', 'Pumps 3 & 4', (r) => on(r, 'pump3.dir', 'pump4.dir')],
  ['leds', 'LEDs', (r) => on(r, 'led_v.level', ...LEDS.map((l) => `led_${l}.level`))],
  ['measure', 'Measure', () => false],
];
const pick = (selected) => (SECTIONS.some(([k]) => k === selected) ? selected : SECTIONS[0][0]);

/** The sections as tabs. */
export function ManualTabs({ r, selected }) {
  if (!r.status) return null;
  const current = pick(selected);
  return html`<nav class="ct-tabs" aria-label="Manual control">
    ${SECTIONS.map(([k, title, isOn]) => html`<a key=${k} class="ct-tab ${k === current ? 'active' : ''} ${isOn(r) ? 'is-on' : ''}"
        href=${href('reactor', r.id, 'manual', k)} aria-current=${k === current ? 'page' : undefined}>
      <span class="ct-tab-title">${title}</span>${isOn(r) && html`<${Badge} tone="ok">on<//>`}</a>`)}
  </nav>`;
}

export function Manual({ r, selected }) {
  if (!r.status) return html`<p class="muted">The reactor does not respond: controls are unavailable.</p>`;
  const ledV = r.vars['hw.led_v.level'];
  const err = manualHeld.value[r.id]?.error;
  const current = pick(selected);
  // The other sections stay mounted: they keep their measurement results.
  const section = (key, content) => html`<div key=${key} hidden=${key !== current}>${content}</div>`;
  return html`
    <div class="rp-manual-top row">
      <p class="muted rp-note">Outputs written here belong to this page until released. Outputs controlled by a controller or by another page are locked.
        The reactor switches them off about 10 s after this page is closed or loses its connection.</p>
      <${AllOff} r=${r} />
    </div>
    ${!manualSession.value && html`<p class="muted">No live connection yet: manual controls are disabled.</p>`}
    ${err && html`<p class="muted">Manual session: ${typeof err === 'string' ? err : describe(err)}</p>`}
    ${section('fill', html`<${Card} title="Filling and cleaning">
      <div class="rp-fill">
        <${Stirring} r=${r} />
        <${Pump} r=${r} n=${1} label="Pump 1 (feed)" />
        <${Pump} r=${r} n=${2} label="Pump 2 (waste)" />
      </div>
    <//>`)}
    ${section('pumps', html`<${Card} title="Pumps 3 and 4">
      <div class="rp-fill"><${Pump} r=${r} n=${3} /><${Pump} r=${r} n=${4} /></div>
    <//>`)}
    ${section('leds', html`<${Card} title="LEDs">
      <div class="rp-leds">
        ${ledV && html`<${Led} r=${r} id="led_v" label="White (virtual)" />`}
        ${LEDS.map((l) => html`<${Led} key=${l} r=${r} id=${'led_' + l} label=${'LED ' + l.toUpperCase()} />`)}
      </div>
    <//>`)}
    ${section('measure', html`<${Card} title="Measurements">
      <div class="rp-fill">
        <div><h4>Temperatures</h4><${Temperatures} r=${r} /></div>
        <div><h4>Optical density</h4><${Od} r=${r} /></div>
        <div><h4>Spectrum</h4><${Spectrum} r=${r} /></div>
        <div><h4>Fluorescence (FP)</h4><${Fp} r=${r} /></div>
      </div>
    <//>`)}`;
}
