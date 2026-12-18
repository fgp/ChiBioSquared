// System → Default Settings: the system defaults of script settings
// (docs/design.md 7.13). One row per setting (input or bidirectional export)
// of the library's scripts (GET /defaults); "Set default" ticked: the value is
// the system default (PUT /defaults/{name}), set in each reactor when it
// starts in a new experiment; unticked: the script's own default, greyed.

import { html, useState, useEffect } from '../lib.js';
import { get, put, describe } from '../api.js';
import { Banner, toast } from '../ui.js';

/** An editor for a value of variable metadata `m`. */
function ValueInput({ m, value, disabled, onCommit }) {
  const [draft, setDraft] = useState(null);
  useEffect(() => setDraft(null), [value]);
  if (m.type === 'bool') {
    return html`<input type="checkbox" disabled=${disabled} checked=${!!value} onChange=${(e) => onCommit(e.target.checked)} />`;
  }
  if (m.choices?.length) {
    return html`<select disabled=${disabled} value=${String(value)}
        onChange=${(e) => onCommit(m.choices.find((c) => String(c) === e.target.value) ?? e.target.value)}>
      ${m.choices.map((c) => html`<option value=${c}>${c}</option>`)}</select>`;
  }
  if (m.type === 'int' || m.type === 'float') {
    const commit = (e) => {
      const raw = e.target.value;
      const x = Number(raw);
      if (raw === '' || !Number.isFinite(x) || x === value) { setDraft(null); return; }
      onCommit(x);
    };
    return html`<input type="number" class="df-num" disabled=${disabled} value=${draft ?? value ?? ''}
      min=${m.min} max=${m.max} step=${m.step ?? (m.type === 'int' ? 1 : 'any')}
      onInput=${(e) => setDraft(e.target.value)} onChange=${commit}
      onKeyDown=${(e) => e.key === 'Enter' && e.target.blur()} />`;
  }
  return html`<input type="text" disabled=${disabled} value=${draft ?? value ?? ''}
    onInput=${(e) => setDraft(e.target.value)}
    onChange=${(e) => (e.target.value !== value ? onCommit(e.target.value) : setDraft(null))} />`;
}

function Row({ row, onChange }) {
  const m = row.meta;
  const set = row.value != null;
  const [busy, setBusy] = useState(false);
  const send = async (value) => {
    setBusy(true);
    try {
      await put(`/defaults/${encodeURIComponent(m.name)}`, { value });
      onChange(value);
    } catch (e) {
      toast(`${m.name}: ${describe(e)}`, 'error');
    } finally {
      setBusy(false);
    }
  };
  const [script, ...rest] = m.name.split('.');
  const range = m.min != null && m.max != null ? `${m.min} … ${m.max}` : '';
  return html`<tr class=${set ? 'df-set' : ''}>
    <td>${script}</td>
    <td class="df-var">${rest.join('.')}</td>
    <td title=${m.description || ''}>${m.label || ''}</td>
    <td class="df-check"><input type="checkbox" aria-label=${`Set default of ${m.name}`} checked=${set} disabled=${busy}
      onChange=${(e) => send(e.target.checked ? m.default : null)} /></td>
    <td class=${'df-value ' + (set ? '' : 'muted')}>
      <${ValueInput} m=${m} value=${set ? row.value : m.default} disabled=${!set || busy} onCommit=${send} />
      ${m.unit && html` <span class="muted">${m.unit}</span>`}
      ${range && html` <span class="muted df-range">(${range})</span>`}
    </td>
  </tr>`;
}

export function DefaultSettings() {
  const [rows, setRows] = useState(null);
  const [err, setErr] = useState(null);
  useEffect(() => {
    get('/defaults').then(setRows, setErr);
  }, []);
  if (err) return html`<${Banner} tone="bad">${describe(err)}<//>`;
  if (!rows) return html`<p class="muted">Loading…</p>`;
  const update = (i) => (value) => setRows((rs) => rs.map((r, j) => (j === i ? { ...r, value } : r)));
  return html`<div class="stack">
    <p class="muted df-note">A default that is set replaces the controller's own one: each reactor gets
      it when it starts in a new experiment, as if it had been set on its Controllers tab. Running reactors
      are not affected.</p>
    <div class="df-wrap"><table class="df-table">
      <thead><tr><th>Script</th><th>Variable</th><th>Label</th><th>Set default</th><th>Default value</th></tr></thead>
      <tbody>${rows.map((r, i) => html`<${Row} key=${r.meta.name} row=${r} onChange=${update(i)} />`)}</tbody>
    </table></div>
  </div>`;
}
