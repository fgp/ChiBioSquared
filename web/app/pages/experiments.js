// Experiments page.
import { html, useState, useEffect, useCallback, useRef } from '../lib.js';
import { get, post, put, del, describe, BASE } from '../api.js';
import { Action, Badge, Banner, Card, KV, openDialog, confirmTyped, toast, useTicker } from '../ui.js';
import { reactorList, reactors, experiment, timeStatus, deviceNow } from '../store.js';
import { dateTime, duration, reactorName } from '../format.js';
import { isActive } from '../states.js';
import { ControllerPicker, joinNew } from '../reactor/setup.js';
import { href } from '../main.js';

const TRUST = {
  synced: 'synchronised (NTP)',
  user_confirmed: 'confirmed by a user',
  unconfirmed: 'not confirmed',
};

/** The name to show for a device in an experiment. */
export function deviceLabel(exp, id) {
  const live = reactors.value[id];
  return exp?.reactor_names?.[id] || (live ? reactorName(live) : `Reactor …${id.slice(-4)}`);
}

// --- notes ---------------------------------------------------------------------------

const NOTES_MAX = 64 * 1024;
const byteLength = (s) => new TextEncoder().encode(s).length;
const notesPath = (folder) => `/experiments/${encodeURIComponent(folder)}/notes`;

/**
 * Notes editor. `saved` is the server's text; the user's unsaved typing is kept
 * when `saved` changes underneath (periodic reloads) unless the text was unedited.
 * `onSave(text)` does the PUT; `extra` is rendered next to the Save button.
 */
function NotesEditor({ saved, onSave, rows = 5, extra, label }) {
  const [text, setText] = useState(saved);
  const [base, setBase] = useState(saved);
  const area = useRef(null);
  const grow = () => {
    const el = area.current;
    if (el) { el.style.height = 'auto'; el.style.height = `${el.scrollHeight + 2}px`; }
  };
  useEffect(() => {
    setText((t) => (t === base ? saved : t));
    setBase(saved);
  }, [saved]);
  useEffect(grow, [text]);
  const dirty = text !== base;
  const bytes = byteLength(text);
  const tooBig = bytes > NOTES_MAX;
  const save = async () => {
    const sent = text;
    await onSave(sent);
    setBase(sent);
  };
  return html`<div class="notes-editor">
    <textarea ref=${area} rows=${rows} value=${text} aria-label=${label || 'Notes'}
      placeholder="Notes about this experiment (strain, medium, settings, observations)…"
      onInput=${(e) => setText(e.target.value)}
      onKeyDown=${(e) => {
        if (e.key === 'Enter' && (e.ctrlKey || e.metaKey) && dirty && !tooBig) {
          e.preventDefault();
          e.target.closest('.notes-editor').querySelector('.btn.primary')?.click();
        }
      }} />
    <div class="row notes-foot">
      <${Action} kind="primary" small disabled=${!dirty || tooBig} run=${save} done="Notes saved">Save<//>
      ${dirty && html`<span class="notes-dirty">unsaved changes</span>`}
      ${extra}
      <span class="notes-count ${tooBig ? 'over' : bytes > NOTES_MAX * 0.9 ? 'near' : ''}">
        ${bytes > NOTES_MAX / 2 || tooBig
          ? `${(bytes / 1024).toFixed(1)} of 64 KiB${tooBig ? ' - too long' : ''}`
          : `${text.length} characters`}
        <span class="muted"> · Ctrl+Enter saves</span></span>
    </div>
  </div>`;
}

function NotesDialog({ exp, close, reload }) {
  return html`<${NotesEditor} saved=${exp.notes || ''} rows=${10}
      onSave=${async (text) => { await put(notesPath(exp.folder), { notes: text }); await reload?.(); close(true); }}
      extra=${html`<button class="btn small" onClick=${() => close()}>Close</button>`} />`;
}

function viewNotes(exp, reload) {
  return openDialog(`Notes: ${exp.name}`, (close) => html`<${NotesDialog} exp=${exp} close=${close} reload=${reload} />`, { wide: true });
}

// --- create ------------------------------------------------------------------

export function newExperimentDialog() {
  return openDialog('New experiment', (close) => html`<${NewExperimentForm} close=${close} />`, { wide: true });
}

function NewExperimentForm({ close }) {
  const [name, setName] = useState('');
  const [unticked, setUnticked] = useState([]); // device IDs; all others are chosen
  const [config, setConfig] = useState(); // the controllers; null: not acceptable, undefined: not known
  useTicker(1000);
  const unconfirmed = timeStatus.value?.trust === 'unconfirmed';
  const trimmed = name.trim();
  const all = reactorList.value;
  const usable = (r) => r.status && r.entry?.hal_state?.state === 'ready';
  const add = all.filter((r) => usable(r) && !unticked.includes(r.id));
  // The library is the same for all reactors: any of them can list it.
  const [lister, setLister] = useState(null);
  const listing = all.find((r) => r.id === lister) || all.find((r) => r.status);
  useEffect(() => { if (listing) setLister(listing.id); }, [listing?.id]);
  const toggle = (id) => setUnticked((c) => (c.includes(id) ? c.filter((x) => x !== id) : [...c, id]));
  const valid = trimmed.length >= 1 && trimmed.length <= 200 && config !== null && (config || !add.length);
  const browser = Date.now();
  const device = deviceNow();
  const diff = (browser - device) / 1000;
  const create = async () => {
    await post('/experiments', { name: trimmed, confirm_time: unconfirmed ? Date.now() : null, default_config: config ?? null });
    toast(`Experiment "${trimmed}" created`, 'ok');
    await Promise.all(add.map(async (r) => {
      try { await joinNew(r.id, config); }
      catch (e) { toast(`${reactorName(r)} was not added: ${describe(e)}. Add it on its Setup tab.`, 'error', 20000); }
    }));
    close(true);
    location.hash = href();
  };
  return html`<label class="field"><span>Name (1–200 characters)</span>
    <input type="text" value=${name} maxlength="200" autofocus placeholder="e.g. Growth curve, strain A"
      onInput=${(e) => setName(e.target.value)}
      onKeyDown=${(e) => { if (e.key === 'Enter' && valid) e.target.closest('.dialog').querySelector('.btn.primary')?.click(); }} />
  </label>
  ${unconfirmed && html`<${Banner} tone="warn">The device clock is not synchronised. Creating the experiment
      sets the device's clock to this browser's time.<//>
    <${KV} rows=${[
      ['This browser', new Date(browser).toLocaleString()],
      ['Device', new Date(device).toLocaleString()],
      ['Difference', Math.abs(diff) < 1 ? 'less than a second' : duration(Math.abs(diff)) + (diff > 0 ? ' (device behind)' : ' (device ahead)')],
    ]} />`}
  <div class="new-exp">
    <div>
      <h4>Reactors</h4>
      <p class="muted">Others can be added later, on their Setup tabs.</p>
      ${all.length === 0 && html`<p class="muted">No reactors found.</p>`}
      ${all.map((r) => html`<label key=${r.id} class="new-reactor">
        <input type="checkbox" checked=${add.includes(r)} disabled=${!usable(r)} onChange=${() => toggle(r.id)} />
        ${reactorName(r)}${!usable(r) && html` <span class="muted">(not ready)</span>`}</label>`)}
    </div>
    <div>
      <h4>Controllers</h4>
      <p class="muted">For the reactors selected here, where they cannot be changed later, and the default for reactors added later.</p>
      ${listing ? html`<${ControllerPicker} r=${listing} onConfig=${setConfig} />`
        : html`<p class="muted">No reactor responds, so the controllers cannot be listed. The default is the standard set.</p>`}
    </div>
  </div>
  <div class="actions">
    <button class="btn" onClick=${() => close()}>Cancel</button>
    <${Action} kind="primary" disabled=${!valid} run=${create}>${unconfirmed ? 'Set the clock and create' : 'Create'}<//>
  </div>`;
}

// --- end -----------------------------------------------------------------------

export async function endExperiment() {
  const exp = experiment.value;
  const joined = reactorList.value.filter((r) => r.status?.joined);
  const running = joined.filter((r) => (r.status?.scripts || []).some(isActive));
  const ok = await confirmTyped('End experiment', {
    phrase: 'yes, end experiment',
    ok: 'End experiment',
    run: () => post('/experiments/current/end'),
    body: html`
    <p>End "<strong>${exp?.name ?? 'the current experiment'}</strong>"? This cannot be undone;
      data stays available for export.</p>
    ${joined.length > 0 && html`<p>Reactors that are part of it:</p>
      <ul>${joined.map((r) => html`<li>${reactorName(r)}${running.includes(r) && html` <${Badge} tone="warn">controllers on, will be switched off<//>`}</li>`)}</ul>`}
    ${running.length > 0 && html`<p><strong>${running.length === 1 ? '1 reactor is' : `${running.length} reactors are`} running controllers</strong>;
      they will be switched off.</p>`}`,
  });
  if (ok) toast('Experiment ended', 'ok');
}

// --- delete ----------------------------------------------------------------------

/** Asks, then deletes a past experiment. Resolves true if it is gone. */
export async function deleteExperiment(exp) {
  const ok = await confirmTyped('Delete experiment', {
    phrase: 'yes, delete the experiment',
    ok: 'Delete experiment',
    run: () => del(`/experiments/${encodeURIComponent(exp.folder)}`),
    body: html`<p>Delete "<strong>${exp.name}</strong>" (${dateTime(exp.created)}) and all its data? This cannot be undone.</p>`,
  });
  if (ok) toast(`Experiment "${exp.name}" deleted`, 'ok');
  return ok;
}

// --- page ------------------------------------------------------------------------------

function RenameField({ exp, id, onSaved }) {
  const current = exp.reactor_names?.[id] || '';
  const [v, setV] = useState(current);
  useEffect(() => setV(current), [current]);
  const dirty = v.trim() !== current;
  const save = async () => { await put(`/reactors/${encodeURIComponent(id)}/name`, { name: v.trim() || null }); onSaved?.(); };
  return html`<div class="row">
    <input type="text" value=${v} maxlength="100" placeholder=${deviceLabel({}, id)} aria-label="Name"
      onInput=${(e) => setV(e.target.value)}
      onKeyDown=${(e) => { if (e.key === 'Enter' && dirty) e.target.nextElementSibling?.click(); }} />
    <${Action} small disabled=${!dirty} run=${save} done="Name saved">Save<//>
  </div>`;
}

/** Downloads everything of an experiment: the CSV of each reactor and the settings. */
export function DownloadData({ exp }) {
  if (!exp.devices.length) return null;
  return html`<a class="btn small" href=${`${BASE}/experiments/${encodeURIComponent(exp.folder)}/data.zip`} download>Download data</a>`;
}

function CurrentCard({ exp, reload }) {
  useTicker(10000);
  return html`<${Card} title=${exp.name} class="exp-current"
      actions=${html`<${Badge} tone="ok">current<//><a class="btn small" href=${href('experiments', exp.folder)}>Details</a><${DownloadData} exp=${exp} /><button class="btn small" onClick=${endExperiment}>End experiment</button>`}>
    <${KV} rows=${[
      ['Created', dateTime(exp.created)],
      ['Age', duration((deviceNow() - exp.created) / 1000)],
      ['Folder', html`<code>${exp.folder}</code>`],
      ['Clock at creation', TRUST[exp.created_clock] || exp.created_clock],
    ]} />
    <h4>Notes</h4>
    <${NotesEditor} saved=${exp.notes || ''}
      onSave=${async (text) => { await put(notesPath(exp.folder || 'current'), { notes: text }); await reload(); }} />
    <h4>Reactors</h4>
    ${exp.devices.length === 0
      ? html`<p class="muted">No reactor has joined yet. Add a reactor on its Setup tab.</p>`
      : html`<table class="table"><thead><tr><th>Reactor</th><th>Name in this experiment</th></tr></thead><tbody>
          ${exp.devices.map((d) => html`<tr key=${d}>
            <td>${deviceLabel(exp, d)}<div class="muted small-id">${d}</div></td>
            <td><${RenameField} exp=${exp} id=${d} onSaved=${reload} /></td>
          </tr>`)}
        </tbody></table>`}
  <//>`;
}

export function Experiments() {
  const [list, setList] = useState(null);
  const [error, setError] = useState(null);
  const cur = experiment.value;
  const reload = useCallback(async () => {
    try { setList(await get('/experiments')); setError(null); } catch (e) { setError(describe(e)); }
  }, []);
  // Reload when the current experiment changes (created, ended, renamed devices).
  const key = cur ? `${cur.folder ?? cur.name}|${cur.devices?.length ?? 0}` : '';
  useEffect(() => { reload(); }, [key, reload]);
  useEffect(() => { const t = setInterval(reload, 15000); return () => clearInterval(t); }, [reload]);

  const current = list?.find((e) => e.current);
  const past = (list || []).filter((e) => !e.current).sort((a, b) => b.created - a.created);

  return html`<div class="experiments stack">
    <div class="row page-head"><h1>Experiments</h1>
      ${!cur && html`<button class="btn primary" onClick=${newExperimentDialog}>New experiment</button>`}</div>
    ${error && html`<${Banner} tone="bad">Could not load experiments: ${error}<//>`}
    ${!list && !error && html`<p class="muted">Loading…</p>`}
    ${list && !current && html`<${Banner} tone="info">No experiment is running. Create one to start recording data.<//>`}
    ${current && html`<${CurrentCard} exp=${current} reload=${reload} />`}
    ${list && html`<${Card} title="Past experiments">
      ${past.length === 0 ? html`<p class="muted">None yet.</p>` : html`<div class="table-scroll"><table class="table">
        <thead><tr><th>Name</th><th>Created</th><th>Ended</th><th>Duration</th><th>Reactors</th><th>Data</th><th>Notes</th><th></th></tr></thead>
        <tbody>${past.map((e) => html`<tr key=${e.folder}>
          <td title=${e.folder}><a href=${href('experiments', e.folder)}>${e.name}</a></td>
          <td>${dateTime(e.created)}</td>
          <td>${e.ended ? dateTime(e.ended) : html`<span class="muted">not recorded</span>`}</td>
          <td>${e.ended ? duration((e.ended - e.created) / 1000) : '–'}</td>
          <td>${e.devices.length}</td>
          <td>${e.devices.length ? html`<${DownloadData} exp=${e} />` : '–'}</td>
          <td>
            <button class="btn small" onClick=${() => viewNotes(e, reload)}>View</button>
          </td>
          <td><button class="btn small danger" onClick=${async () => { if (await deleteExperiment(e)) reload(); }}>Delete</button></td>
        </tr>`)}</tbody></table></div>`}
    <//>`}
  </div>`;
}
