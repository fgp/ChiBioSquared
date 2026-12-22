// Setup tab: choose the controllers (scripts) a reactor runs in
// the experiment and add it (once per experiment).

import { html, useState, useEffect } from '../lib.js';
import { get, post, describe } from '../api.js';
import { Action, Banner, Card, KV, confirm, toast } from '../ui.js';
import { experiment, reactors } from '../store.js';
import { href } from '../main.js';

const libCache = new Map(); // reactor id -> Promise of the library listing

/** The script library of a reactor (GET /library), fetched once per reactor. */
export function loadLibrary(id) {
  if (!libCache.has(id)) {
    const p = get(`/reactors/${encodeURIComponent(id)}/library`);
    p.catch(() => libCache.delete(id));
    libCache.set(id, p);
  }
  return libCache.get(id);
}

/** `{lib, error}`: lib is null until loaded. */
export function useLibrary(r) {
  const [st, setSt] = useState({ lib: null, error: null });
  useEffect(() => {
    let live = true;
    loadLibrary(r.id).then((lib) => live && setSt({ lib, error: null }),
      (error) => live && setSt({ lib: null, error }));
    return () => { live = false; };
  }, [r.id]);
  return st;
}

const configOf = (lib, sel) => ({
  scripts: lib.filter((l) => sel.has(l.name)).map((l) => ({ name: l.name, path: l.path })),
});

/** Validation of the selection by the backend (debounced): {errors, warnings} or null. */
function useValidation(r, lib, sel) {
  const [res, setRes] = useState(null);
  const [fail, setFail] = useState(null);
  useEffect(() => {
    let live = true;
    const t = setTimeout(async () => {
      try {
        const v = await post(`/reactors/${encodeURIComponent(r.id)}/validate`, configOf(lib, sel));
        if (live) { setRes(v); setFail(null); }
      } catch (e) { if (live) { setRes(null); setFail(describe(e)); } }
    }, 250);
    return () => { live = false; clearTimeout(t); };
  }, [r.id, lib, sel]);
  return { res, fail };
}

const msg = (p) => (p.script ? `${p.script}: ${p.message}` : p.message);

/**
 * Check boxes for the controllers, checked by the backend of reactor `r` as the
 * user ticks. `defaults` (a run configuration) is preselected, else the standard
 * set. `onConfig` gets the run configuration, or null while it is not
 * acceptable.
 */
export function ControllerPicker({ r, defaults, onConfig }) {
  const { lib, error } = useLibrary(r);
  if (error) return html`<${Banner} tone="bad">Controllers: ${describe(error)}<//>`;
  if (!lib) return html`<p class="muted">Loading the controllers…</p>`;
  return html`<${Picker} r=${r} lib=${lib} defaults=${defaults} onConfig=${onConfig} />`;
}

function Picker({ r, lib, defaults, onConfig }) {
  const [sel, setSel] = useState(() => new Set(defaults ? defaults.scripts.map((s) => s.name)
    : lib.filter((l) => l.standard).map((l) => l.name)));
  const toggle = (n) => setSel((old) => {
    const s = new Set(old);
    s.has(n) ? s.delete(n) : s.add(n);
    return s;
  });
  const { res, fail } = useValidation(r, lib, sel);
  const errors = res?.errors || [];
  const warnings = res?.warnings || [];
  const blocked = !res || errors.length > 0;
  useEffect(() => { onConfig(blocked ? null : configOf(lib, sel)); }, [blocked, lib, sel]);
  const item = (l) => html`<label class="su-item">
    <input type="checkbox" checked=${sel.has(l.name)} disabled=${!!l.error} onChange=${() => toggle(l.name)} />
    <span><b>${l.title || l.name}</b> <span class="muted su-name">${l.name}</span>
      ${l.description && html`<span class="su-note">${l.description}</span>`}
      ${l.error && html`<span class="su-note su-error">Does not load: ${l.error}</span>`}</span></label>`;
  const std = lib.filter((l) => l.standard);
  const other = lib.filter((l) => !l.standard);
  return html`
    <div class="su-group"><h4>Standard set</h4>${std.map(item)}</div>
    ${other.length > 0 && html`<div class="su-group"><h4>More controllers</h4>${other.map(item)}</div>`}
    ${fail && html`<${Banner} tone="bad">${fail}<//>`}
    ${errors.map((p) => html`<${Banner} tone="bad">${msg(p)}<//>`)}
    ${warnings.map((p) => html`<${Banner} tone="warn">${msg(p)}<//>`)}`;
}

/** Adds a reactor to the experiment just created: it may take a few seconds to
 *  learn of the experiment and of the confirmed time. */
export async function joinNew(id, config) {
  for (let left = 10; ; left--) {
    try { return await post(`/reactors/${encodeURIComponent(id)}/join`, config); }
    catch (e) {
      if (!left || !['no_experiment', 'clock_unconfirmed'].includes(e.kind)) throw e;
      await new Promise((ok) => setTimeout(ok, 1000));
    }
  }
}

function AddForm({ r }) {
  const [config, setConfig] = useState(null);
  const add = async () => {
    const ok = await confirm('Add to the experiment',
      `Add ${r.entry?.slot || 'this reactor'} to the experiment "${experiment.value.name}" with: ${config.scripts.map((s) => s.name).join(', ')}. ` +
      'This is done once per experiment. More controllers can be added later on the Controllers tab, none removed. All of them start switched off.',
      { ok: 'Add to experiment' });
    if (!ok) return;
    await post(`/reactors/${encodeURIComponent(r.id)}/join`, config);
    toast('Reactor added; all controllers are off', 'ok');
    // Switch tabs once the stream shows it (at most a few seconds), so the
    // Controllers tab does not first show the old "not added" state.
    for (let i = 0; i < 50 && !reactors.value[r.id]?.status?.joined; i++) await new Promise((ok) => setTimeout(ok, 100));
    location.hash = href('reactor', r.id, 'controllers');
  };
  return html`<${Card} title="Choose the controllers">
    <p class="muted">Each controller can be switched on and off later. The experiment's default controllers are preselected.</p>
    <${ControllerPicker} r=${r} defaults=${experiment.value.default_config} onConfig=${setConfig} />
    <div class="actions su-actions">
      <${Action} kind="primary" disabled=${!config} run=${add}>Add to experiment<//>
    </div>
  <//>`;
}

export function Setup({ r }) {
  const exp = experiment.value;
  const st = r.status;
  if (!st) return html`<${Banner} tone="bad">The reactor process does not respond.<//>`;
  // The manager's: a refused join, resume or run, until a later start succeeds.
  const joinError = st.join_error && html`<${Banner} tone="bad">Joining the experiment failed: ${st.join_error}<//>`;
  if (st.joined) {
    return html`${joinError}<${Card} title="Setup of this experiment">
      <p>This reactor is part of ${exp ? html`the experiment <b>${exp.name}</b>` : 'the experiment'}. Switch the controllers on and off on the
        <a href=${href('reactor', r.id, 'controllers')}>Controllers</a> tab; more can be added there (none removed).</p>
      <table class="su-table">
        <thead><tr><th>Controller</th></tr></thead>
        <tbody>${(st.scripts || []).map((s) => html`<tr><td><b>${s.name}</b></td></tr>`)}</tbody>
      </table>
    <//>`;
  }
  if (!exp) {
    return html`<${Card} title="Setup">
      <p>There is no experiment yet. A reactor can only be added to a running experiment.</p>
      <a class="btn primary" href=${href('experiments')}>Go to Experiments</a>
    <//>`;
  }
  return html`${joinError}<${AddForm} key=${exp.folder} r=${r} />`;
}
