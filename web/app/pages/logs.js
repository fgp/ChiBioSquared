// Log page and a reactor's Log tab: the journal through the manager's `logs`
// (GET /api/v2/logs; docs/rpc-methods.md). Newest entries on top; "Load
// older" pages back, "Follow" long-polls for new ones.

import { html, useState, useEffect, useRef } from '../lib.js';
import { reactorList } from '../store.js';
import { Banner, Card, toast } from '../ui.js';
import { get, describe } from '../api.js';
import { reactorName } from '../format.js';

/** The stack's processes (their SYSLOG_IDENTIFIER). */
const PROCESSES = ['chibio-supervisor', 'chibio-hal', 'chibio-reactor', 'chibio-datalogger', 'chibio-manager', 'chibio-web'];

const LEVELS = [
  ['', 'All levels'],
  ['6', 'Info and above'],
  ['5', 'Notice and above'],
  ['4', 'Warnings and above'],
  ['3', 'Errors and above'],
];

const NAMES = ['emerg', 'alert', 'crit', 'error', 'warn', 'notice', 'info', 'debug'];
const levelClass = (p) => (p == null ? 'lv-none' : p <= 3 ? 'lv-err' : p === 4 ? 'lv-warn' : p === 5 ? 'lv-notice' : p === 6 ? 'lv-info' : 'lv-debug');

/** Entries kept in view; beyond it the oldest go. */
const KEEP = 5000;
const PAGE = 200;
const WAIT_MS = 10000;

function query(f, extra) {
  const p = new URLSearchParams();
  if (f.scope !== 'chibiosq') p.set('scope', f.scope);
  if (f.level) p.set('max_priority', f.level);
  for (const k of ['process', 'device', 'script', 'text']) if (f[k]?.trim()) p.set(k, f[k].trim());
  for (const [k, v] of Object.entries(extra)) if (v != null) p.set(k, v);
  return '/logs?' + p.toString();
}

function stamp(us) {
  const d = new Date(us / 1000);
  const ms = String(d.getMilliseconds()).padStart(3, '0');
  return d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false }) + '.' + ms;
}

function sameDay(a, b) {
  return new Date(a / 1000).toDateString() === new Date(b / 1000).toDateString();
}

/** A filter text field that applies after a pause in typing. */
function Lazy({ value, onChange, ...props }) {
  const [v, setV] = useState(value);
  useEffect(() => setV(value), [value]);
  useEffect(() => {
    if (v === value) return undefined;
    const t = setTimeout(() => onChange(v), 400);
    return () => clearTimeout(t);
  }, [v]);
  return html`<input type="text" value=${v} onInput=${(e) => setV(e.target.value)}
    onKeyDown=${(e) => e.key === 'Enter' && onChange(v)} ...${props} />`;
}

/**
 * The log view. `device`: fixed to this reactor (its Log tab); else every
 * filter is free.
 */
export function LogView({ device }) {
  const [f, setF] = useState({ scope: 'chibiosq', level: '6', process: '', device: device || '', script: '', text: '' });
  const [entries, setEntries] = useState([]);
  const [older, setOlder] = useState(null);
  const [trimmed, setTrimmed] = useState(false);
  const [state, setState] = useState({ loading: true, error: null });
  const [follow, setFollow] = useState(true);
  const [details, setDetails] = useState(false);
  // The position to follow from: the newest cursor, else a time.
  const pos = useRef({ cursor: null, since: null });
  // Bumped at every reload: stale answers are dropped.
  const gen = useRef(0);

  const set = (k) => (v) => setF((x) => ({ ...x, [k]: v }));

  const add = (fresh) => {
    if (!fresh.length) return;
    setEntries((es) => {
      const all = [...fresh.slice().reverse(), ...es];
      if (all.length > KEEP) { setTrimmed(true); setOlder(null); return all.slice(0, KEEP); }
      return all;
    });
  };

  // The newest page at every filter change.
  useEffect(() => {
    const g = ++gen.current;
    setEntries([]); setOlder(null); setTrimmed(false); setState({ loading: true, error: null });
    pos.current = { cursor: null, since: null };
    get(query(f, { limit: PAGE })).then((p) => {
      if (g !== gen.current) return;
      setEntries(p.entries.slice().reverse());
      setOlder(p.older);
      pos.current = { cursor: p.newer, since: p.now_us };
      setState({ loading: false, error: null });
    }, (e) => g === gen.current && setState({ loading: false, error: describe(e) }));
  }, [f.scope, f.level, f.process, f.device, f.script, f.text]);

  // Following: one long poll after the other.
  useEffect(() => {
    if (!follow || state.loading || state.error) return undefined;
    const g = gen.current;
    let stop = false;
    (async () => {
      while (!stop && g === gen.current) {
        const { cursor, since } = pos.current;
        try {
          const p = await get(query(f, { direction: 'newer', limit: PAGE, wait_ms: WAIT_MS, ...(cursor ? { cursor } : { since_us: since }) }));
          if (stop || g !== gen.current) return;
          if (p.newer) pos.current = { cursor: p.newer, since: null };
          add(p.entries);
        } catch (e) {
          if (stop || g !== gen.current) return;
          await new Promise((r) => setTimeout(r, 2000));
        }
      }
    })();
    return () => { stop = true; };
    // (A filter change reloads: `loading` goes true, then false, and the
    // loop starts again from the new page.)
  }, [follow, state.loading, state.error]);

  const [busy, setBusy] = useState(false);
  const loadOlder = async () => {
    const g = gen.current;
    setBusy(true);
    try {
      const p = await get(query(f, { cursor: older, limit: PAGE }));
      if (g !== gen.current) return;
      setEntries((es) => [...es, ...p.entries.slice().reverse()]);
      setOlder(p.older);
    } catch (e) {
      toast(describe(e), 'error');
    } finally { setBusy(false); }
  };

  const reactors = reactorList.value;
  const names = Object.fromEntries(reactors.map((r) => [r.id, reactorName(r)]));
  const scripts = [...new Set(reactors.flatMap((r) => (r.status?.scripts || []).map((s) => s.name)))].sort();
  const processes = f.scope === 'all' ? [...new Set([...PROCESSES, ...entries.map((e) => e.process)])].sort() : PROCESSES;

  const filters = html`<div class="log-filters">
    ${!device && html`<label class="field"><span>Show</span>
      <select value=${f.scope} onChange=${(e) => set('scope')(e.target.value)}>
        <option value="chibiosq">Chi.Bio only</option><option value="all">Whole system</option>
      </select></label>`}
    <label class="field"><span>Level</span>
      <select value=${f.level} onChange=${(e) => set('level')(e.target.value)}>
        ${LEVELS.map(([v, l]) => html`<option value=${v}>${l}</option>`)}
      </select></label>
    <label class="field"><span>Process</span>
      <${Lazy} list="log-processes" value=${f.process} onChange=${set('process')} placeholder="all" />
      <datalist id="log-processes">${processes.map((p) => html`<option value=${p} />`)}</datalist></label>
    ${!device && html`<label class="field"><span>Reactor</span>
      <${Lazy} list="log-devices" value=${f.device} onChange=${set('device')} placeholder="all" />
      <datalist id="log-devices">${reactors.map((r) => html`<option value=${r.id}>${names[r.id]}</option>`)}</datalist></label>`}
    <label class="field"><span>Script</span>
      <${Lazy} list="log-scripts" value=${f.script} onChange=${set('script')} placeholder="all" />
      <datalist id="log-scripts">${scripts.map((s) => html`<option value=${s} />`)}</datalist></label>
    <label class="field log-text"><span>Message contains</span>
      <${Lazy} value=${f.text} onChange=${set('text')} placeholder="text" /></label>
    <label class="log-check"><input type="checkbox" checked=${follow} onChange=${(e) => setFollow(e.target.checked)} /> Follow</label>
    <label class="log-check"><input type="checkbox" checked=${details} onChange=${(e) => setDetails(e.target.checked)} /> Details</label>
  </div>`;

  let prev = null;
  const rows = entries.map((e, i) => {
    const day = !prev || !sameDay(prev, e.time_us);
    prev = e.time_us;
    const fields = Object.entries(e.fields || {});
    return html`<tr key=${i} class=${levelClass(e.priority)}>
      <td class="log-time" title=${new Date(e.time_us / 1000).toLocaleString()}>
        ${day && html`<div class="muted">${new Date(e.time_us / 1000).toLocaleDateString()}</div>`}${stamp(e.time_us)}</td>
      <td><span class="log-level">${e.priority == null ? '' : NAMES[e.priority] || e.priority}</span></td>
      <td class="log-nw">${e.process}</td>
      ${!device && html`<td class="log-nw" title=${e.device || ''}>${e.device ? names[e.device] || e.device : ''}</td>`}
      <td class="log-nw">${e.script || ''}</td>
      <td class="log-msg">${e.message}
        ${details && fields.length > 0 && html`<div class="log-fields">${fields.map(([k, v]) => html`<span>${k}=${v}</span>`)}</div>`}</td>
    </tr>`;
  });

  return html`<${Card} title=${device ? 'Log' : 'Log entries'} class="log-card">
    ${filters}
    ${state.error && html`<${Banner} tone="bad">${state.error}<//>`}
    <div class="log-scroll"><table class="table log-table">
      <thead><tr><th>Time</th><th>Level</th><th>Process</th>${!device && html`<th>Reactor</th>`}<th>Script</th><th>Message</th></tr></thead>
      <tbody>${rows}</tbody>
    </table></div>
    ${state.loading ? html`<p class="muted">Loading…</p>`
      : entries.length === 0 && !state.error && html`<p class="muted">No log entries${older ? ' in the newest part of the journal' : ''}.</p>`}
    <div class="row log-more">
      ${older && html`<button class="btn small ${busy ? 'busy' : ''}" disabled=${busy} onClick=${loadOlder}>Load older</button>`}
      ${!older && !state.loading && !trimmed && entries.length > 0 && html`<span class="muted">Start of the log.</span>`}
      ${trimmed && html`<span class="muted">Only the newest ${KEEP} entries are kept here; change a filter to page back.</span>`}
    </div>
  <//>`;
}

/** The Log page. */
export function Logs() {
  return html`<div class="stack"><h1>Log</h1><${LogView} /></div>`;
}
