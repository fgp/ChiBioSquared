// Reactors page: the reactors on the left, and one reactor with its header and
// tabs (docs/design.md, "The browser app").

import { html } from '../lib.js';
import { reactors, reactorList } from '../store.js';
import { Badge, Banner, openDialog, toast } from '../ui.js';
import { put, describe } from '../api.js';
import { reactorName } from '../format.js';
import { StateBadges, script } from '../states.js';
import { href } from '../main.js';
import { Dashboard } from '../reactor/dashboard.js';
import { Manual, ManualTabs } from '../reactor/manual.js';
import { Setup } from '../reactor/setup.js';
import { Controllers, ControllerTabs } from '../reactor/controllers.js';
import { LogView } from './logs.js';

const TABS = [
  ['dashboard', 'Dashboard'],
  ['controllers', 'Controllers'],
  ['manual', 'Manual'],
  ['setup', 'Setup'],
  ['log', 'Log'],
];

function renameDialog(r) {
  return openDialog('Rename the reactor', (close) => {
    const save = async (name) => {
      try {
        await put(`/reactors/${encodeURIComponent(r.id)}/name`, { name: name.trim() || null });
        close(true);
      } catch (e) { toast(describe(e), 'error'); }
    };
    return html`<form onSubmit=${(e) => { e.preventDefault(); save(e.target.elements.name.value); }}>
      <label class="field"><span>Name (empty: use the slot)</span>
        <input name="name" type="text" maxlength="40" value=${r.entry?.name || ''} autofocus /></label>
      <div class="actions">
        <button type="button" class="btn" onClick=${() => close()}>Cancel</button>
        <button type="submit" class="btn primary">Save</button>
      </div></form>`;
  });
}

/** The reactor shown last, for the Reactors tab of the top bar. */
let last;

/** All reactors as tabs on the left; the selected one next to them. */
export function Reactors({ id, tab, sub }) {
  const list = reactorList.value;
  if (id) last = id;
  const shown = id || (list.find((r) => r.id === last) || list[0])?.id;
  if (!shown) {
    return html`<${Banner} tone="info">No reactors found. Plug a reactor in, then rescan the slots:
      <a href=${href('system')}>System → Rescan</a>.<//>`;
  }
  const SubTabs = { controllers: ControllerTabs, manual: ManualTabs }[tab];
  // Another reactor opens on the same tab, with the same controller if it
  // has that one.
  const link = (r) => (!tab ? href('reactor', r.id)
    : tab === 'controllers' && sub && script(r, sub) ? href('reactor', r.id, tab, sub)
      : href('reactor', r.id, tab));
  return html`<div class="rs">
    <div class="rs-side"><nav class="rs-tabs" aria-label="Reactors">
      ${list.map((r) => html`<a key=${r.id} class=${'rs-tab ' + (r.id === shown ? 'active' : '')}
          href=${link(r)} aria-current=${r.id === shown ? 'page' : undefined}>${reactorName(r)}</a>`)}
    </nav>
    ${SubTabs && reactors.value[shown]
      && html`<${SubTabs} key=${shown} r=${reactors.value[shown]} selected=${sub} />`}
    </div>
    <${ReactorPage} key=${shown} id=${shown} tab=${tab} sub=${sub} />
  </div>`;
}

function ReactorPage({ id, tab, sub }) {
  const r = reactors.value[id];
  if (!r) {
    return html`<${Banner} tone="warn">No reactor with the ID ${id}. It may be unplugged or not detected yet.
      <a href="#/">Back to the Dashboard</a><//>`;
  }
  const t = TABS.some(([k]) => k === tab) ? tab : 'dashboard';
  let body;
  switch (t) {
    case 'dashboard': body = html`<${Dashboard} r=${r} />`; break;
    case 'manual': body = html`<${Manual} r=${r} selected=${sub} />`; break;
    case 'controllers': body = html`<${Controllers} r=${r} selected=${sub} />`; break;
    case 'log': body = html`<${LogView} device=${id} />`; break;
    default: body = html`<${Setup} r=${r} />`;
  }
  return html`<div class="rp">
    <header class="rp-head">
      <h1>${reactorName(r)}</h1>
      <button class="btn small" onClick=${() => renameDialog(r)} title="Rename">Rename</button>
      ${r.entry?.slot && html`<${Badge} tone="off">${r.entry.slot}<//>`}
      <${StateBadges} r=${r} />
      <span class="muted rp-id">${r.id}</span>
    </header>
    ${!r.status && html`<${Banner} tone="bad">The reactor process does not respond${r.status_error?.message ? `: ${r.status_error.message}` : ''}.<//>`}
    <nav class="rp-tabs">
      ${TABS.map(([k, label]) => html`<a class=${'rp-tab ' + (k === t ? 'active' : '')} href=${href('reactor', id, k)}>${label}</a>`)}
    </nav>
    <div class="rp-body stack">${body}</div>
  </div>`;
}
