// The Variables tab (docs/design.md 7.14): every variable in the live view,
// one row each, with one column per reactor of the experiment showing its
// current value. A red dot marks the reactors that record the variable —
// that is `record` as the reactor applies it, its script's declaration and
// the user's override together, so the dot is the truth, not a wish.
//
// The two tape-player buttons left of the first value column record and stop
// recording (PUT /variables/{name}/meta/record), on every reactor that has
// the variable. Nothing here is updated optimistically: the dots change when
// the new metadata reaches the live view, so a reactor that refuses (its
// script declares `record: true`, which is never taken away) simply shows no
// change.

import { html, useState } from '../lib.js';
import { put, describe } from '../api.js';
import { toast } from '../ui.js';
import { reactorList } from '../store.js';
import { reactorName } from '../format.js';

/** A value as the variable's own metadata asks for it. */
function readout(m, v) {
  if (v == null) return '';
  if (typeof v === 'boolean') return v ? 'yes' : 'no';
  // `hw.*` and other variables without a `precision` would otherwise show a
  // float as long as it is (0.1934999999999994): whole numbers as they are,
  // the rest to three digits unless the metadata asks for another.
  if (typeof v === 'number') {
    const t = m?.precision != null ? v.toFixed(m.precision) : Number.isInteger(v) ? String(v) : v.toFixed(3);
    return `${t}${m?.unit ? ` ${m.unit}` : ''}`;
  }
  return String(v);
}

/** One row per variable name, in the union of the reactors' live views. */
function rowsOf(reactors) {
  const by = new Map();
  for (const r of reactors) {
    for (const [name, v] of Object.entries(r.vars || {})) {
      let row = by.get(name);
      if (!row) by.set(name, (row = { name, label: v.meta?.label || '', cells: {} }));
      // The label may differ between reactors running different versions of
      // a script: the first one found names the row, each cell keeps its own
      // reactor's metadata for the value.
      if (!row.label && v.meta?.label) row.label = v.meta.label;
      row.cells[r.id] = { value: v.value, meta: v.meta, record: !!v.meta?.record };
    }
  }
  return [...by.values()].sort((a, b) => a.name.localeCompare(b.name));
}

function Row({ row, reactors }) {
  const [busy, setBusy] = useState(false);
  const send = async (record) => {
    setBusy(true);
    try {
      const applied = await put(`/variables/${encodeURIComponent(row.name)}/meta/record`, { value: record });
      if (!applied.length) toast(`${row.name}: no reactor took it`, 'warn');
    } catch (e) {
      toast(`${row.name}: ${describe(e)}`, 'error');
    } finally {
      setBusy(false);
    }
  };
  const [ns, ...rest] = row.name.split('.');
  return html`<tr>
    <td class="vt-ns">${ns}</td>
    <td class="vt-var">${rest.join('.')}</td>
    <td class="vt-label">${row.label}</td>
    <td class="vt-tape">
      <button class="vt-btn" disabled=${busy} title=${`Record ${row.name}`}
        aria-label=${`Record ${row.name}`} onClick=${() => send(true)}>●</button>
      <button class="vt-btn" disabled=${busy} title=${`Stop recording ${row.name}`}
        aria-label=${`Stop recording ${row.name}`} onClick=${() => send(false)}>■</button>
    </td>
    ${reactors.map((r) => {
      const c = row.cells[r.id];
      if (!c) return html`<td class="vt-val muted" title="not on this reactor">–</td>`;
      return html`<td class="vt-val">
        ${c.record && html`<span class="vt-dot" title="recorded"></span>`}
        ${readout(c.meta, c.value)}
      </td>`;
    })}
  </tr>`;
}

export function Variables() {
  const reactors = reactorList.value;
  if (!reactors.length) return html`<p class="muted">No reactor is running.</p>`;
  const rows = rowsOf(reactors);
  return html`<div class="stack">
    <p class="muted vt-note">A variable with a red dot has a history on that reactor: the plots and the CSV
      export read it. Recording can be switched on and off while the experiment runs; a variable whose
      script declares it recorded cannot be switched off.</p>
    <div class="vt-wrap"><table class="vt-table">
      <thead><tr>
        <th>Script</th><th>Variable</th><th>Label</th><th>Record</th>
        ${reactors.map((r) => html`<th class="vt-val">${reactorName(r)}</th>`)}
      </tr></thead>
      <tbody>${rows.map((r) => html`<${Row} key=${r.name} row=${r} reactors=${reactors} />`)}</tbody>
    </table></div>
  </div>`;
}
