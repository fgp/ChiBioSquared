// Controllers tab: the attached scripts as tabs on the left, under the reactors
// (`ControllerTabs`, placed by pages/reactor.js; the selected one is
// in the URL: #/reactor/<id>/controllers/<script>), and the panel of the selected
// script with an on/off switch and its settings. Settings are options / writable
// exports of the script, written with PUT /variables/{name}; the backend
// accepts changes while a script is on or off, so they are allowed anytime
// (a running script picks them up at its next run).

import { html, useState } from '../lib.js';
import { post, put, describe } from '../api.js';
import { Action, Badge, Banner, KV, toast, useDraft } from '../ui.js';
import { val } from '../store.js';
import { isActive, ScriptBadge } from '../states.js';
import { href } from '../main.js';
import { useLibrary } from './setup.js';

const rid = (r) => encodeURIComponent(r.id);

// --- one setting -----------------------------------------------------------------

const meta = (r, name) => r.vars?.[name]?.meta;

/** An input for variable `name`, from its metadata; writes on change. */
function Field({ r, name }) {
  const v = val(r, name);
  const dr = useDraft(v); // hooks before any early return
  const draft = dr.text;
  const setDraft = (t) => (t == null ? dr.reset() : dr.edit(t));
  const m = meta(r, name);
  if (!m) return null;
  const lab = m.label || name;
  const write = async (x) => {
    try { const res = await put(`/reactors/${rid(r)}/variables/${name}`, { value: x }); dr.sent(res.value); }
    catch (e) { toast(`${lab}: ${describe(e)}`, 'error'); dr.reset(); }
  };
  const unit = m.unit ? html`<span class="muted ct-unit">${m.unit}</span>` : null;
  const range = m.min != null && m.max != null ? `range ${m.min} … ${m.max}` : '';
  // Set by another script while that is on: read-only.
  const by = m.controlled_by;
  let input;
  if (m.type === 'bool') {
    input = html`<input type="checkbox" disabled=${!!by} checked=${!!v} onChange=${(e) => write(e.target.checked)} />`;
  } else if (m.choices?.length) {
    // Choices may be strings or ints: send the choice itself, not the option text.
    input = html`<select disabled=${!!by} value=${String(v)} onChange=${(e) => write(m.choices.find((c) => String(c) === e.target.value) ?? e.target.value)}>
      ${(m.choices.includes(v) ? m.choices : [v, ...m.choices]).map((c) => html`<option value=${c}>${c}</option>`)}</select>`;
  } else if (m.type === 'int' || m.type === 'float') {
    const commit = (e) => {
      const raw = e.target.value;
      const x = Number(raw);
      if (raw === '' || !Number.isFinite(x)) { setDraft(null); return; }
      if (x !== v) write(x); else setDraft(null);
    };
    input = html`<input type="number" disabled=${!!by} class="ct-num" value=${draft ?? v ?? ''} min=${m.min} max=${m.max}
      step=${m.step ?? (m.type === 'int' ? 1 : 'any')} onInput=${(e) => setDraft(e.target.value)} onChange=${commit}
      onKeyDown=${(e) => e.key === 'Enter' && e.target.blur()} />`;
  } else {
    input = html`<input type="text" disabled=${!!by} value=${draft ?? v ?? ''} onInput=${(e) => setDraft(e.target.value)}
      onBlur=${() => draft != null && (draft !== v ? write(draft) : setDraft(null))}
      onKeyDown=${(e) => e.key === 'Enter' && e.target.blur()} />`;
  }
  return html`<label class="ct-field" title=${m.description || ''}>
    <span class="ct-label">${lab}</span>
    <span class="ct-input">${input}${unit}${by && html` <${Badge} tone="info">controlled by ${by}<//>`}</span>
    <span class="ct-help muted">${[range, m.description].filter(Boolean).join(' · ')}</span>
  </label>`;
}

/** A read-out value, formatted with the variable's precision. */
function readout(m, v) {
  if (v == null) return null;
  if (typeof v === 'boolean') return v ? 'yes' : 'no';
  if (typeof v === 'number') return `${m.precision != null ? v.toFixed(m.precision) : String(v)}${m.unit ? ` ${m.unit}` : ''}`;
  return String(v);
}

/** The labelled variables of script `s`, as groups [{title, items: [meta]}] in order of first appearance. */
function groupsOf(r, s, advanced, lib) {
  const out = [];
  // Declaration order comes from the library listing; the variable snapshot is sorted by name.
  const order = (lib?.exports || []).map((m) => m.name);
  const at = (n) => (order.includes(n) ? order.indexOf(n) : order.length);
  const metas = Object.values(r.vars || {}).map((x) => x.meta).sort((a, b) => at(a.name) - at(b.name));
  for (const m of metas) {
    // The script's own variables; raw outputs it owns (hw.heater.duty,
    // pumps, ...) are written by the script, never here (Manual shows them).
    if (m.owner !== `script:${s}` || m.kind === 'raw' || !!m.advanced !== advanced) continue;
    if (!m.writable && !m.label) continue;
    const title = m.group || 'Settings';
    let g = out.find((x) => x.title === title);
    if (!g) out.push(g = { title, items: [] });
    g.items.push(m);
  }
  return out;
}

/** The button of an exported event; it works while the script is on. */
function EventButton({ r, m }) {
  const on = (r.status?.scripts || []).some((s) => m.owner === `script:${s.name}` && isActive(s));
  return html`<div class="ct-event"><${Action} disabled=${!on} title=${on ? '' : 'Switch this on first'} done=${`${m.label || m.name}: started`}
      run=${() => put(`/reactors/${rid(r)}/variables/${m.name}`, { value: true })}>${m.label || m.name}<//>
    <span class="ct-help muted">${m.description}</span></div>`;
}

function Group({ r, g }) {
  const buttons = g.items.filter((m) => m.kind === 'event');
  const fields = g.items.filter((m) => m.writable && m.kind !== 'event');
  const rows = g.items.filter((m) => !m.writable).map((m) => [m.label || m.name, readout(m, val(r, m.name))]).filter((x) => x[1] != null);
  return html`<div class="ct-group"><h4>${g.title}</h4>
    ${fields.length > 0 && html`<div class="ct-fields">${fields.map((m) => html`<${Field} key=${m.name} r=${r} name=${m.name} />`)}</div>`}
    ${buttons.map((m) => html`<${EventButton} key=${m.name} r=${r} m=${m} />`)}
    ${rows.length > 0 && html`<${KV} rows=${rows} />`}</div>`;
}

// --- panel ----------------------------------------------------------------------------

function Switch({ on, busy, onChange, label }) {
  return html`<button class="ct-switch ${on ? 'on' : ''}" role="switch" aria-checked=${on} aria-label=${label}
    disabled=${busy} onClick=${() => onChange(!on)}><span class="ct-knob"></span></button>`;
}

function Panel({ r, s, lib }) {
  const [busy, setBusy] = useState(false);
  const on = isActive(s);
  const title = lib?.title || s.name;
  const toggle = async (want) => {
    setBusy(true);
    try {
      await post(`/reactors/${rid(r)}/scripts/${s.name}/${want ? 'activate' : 'deactivate'}`);
    } catch (e) {
      toast(describe(e), 'error');
    } finally { setBusy(false); }
  };
  const main = groupsOf(r, s.name, false, lib);
  const adv = groupsOf(r, s.name, true, lib);
  const body = html`${lib?.description && html`<p class="muted">${lib.description}</p>`}
    ${main.map((g) => html`<${Group} key=${g.title} r=${r} g=${g} />`)}
    ${adv.length > 0 && html`<details class="ct-adv"><summary>Advanced</summary>
      ${adv.map((g) => html`<${Group} key=${g.title} r=${r} g=${g} />`)}</details>`}
    ${main.length + adv.length === 0 && html`<p class="muted">No settings.</p>`}`;
  return html`<section class="card ct-panel ${on ? 'is-on' : ''} ${s.last_error ? 'is-errored' : ''}">
    <header>
      <h3>${title} <span class="muted ct-name">${s.name}</span></h3>
      <div class="card-actions ct-state">
        <${ScriptBadge} s=${s} />
        <${Switch} on=${on} busy=${busy} onChange=${toggle} label=${`${title} on/off`} />
      </div>
    </header>
    <div class="card-body stack">
      ${s.last_error && html`<${Banner} tone="warn">The last run failed: ${s.last_error.message}<//>`}
      ${body}
      ${!on && html`<div class="muted ct-note">Settings can be changed while this is off; they apply when it is switched on.</div>`}
    </div>
  </section>`;
}

/** One script in the list on the left, with its state. */
function Tab({ r, s, lib, active }) {
  return html`<a class="ct-tab ${active ? 'active' : ''} ${isActive(s) ? 'is-on' : ''} ${s.last_error ? 'is-errored' : ''}"
      href=${href('reactor', r.id, 'controllers', s.name)} aria-current=${active ? 'page' : undefined}>
    <span class="ct-tab-title">${lib?.title || s.name}</span>
    <${ScriptBadge} s=${s} />
  </a>`;
}

const pick = (scripts, selected) => scripts.find((s) => s.name === selected) || scripts[0];
const titles = (lib) => Object.fromEntries((lib || []).map((l) => [l.name, l]));

/** The controllers of a reactor as tabs; nothing if it has none to show. */
export function ControllerTabs({ r, selected }) {
  const { lib } = useLibrary(r);
  const scripts = (r.status?.joined && r.status.scripts) || [];
  if (!scripts.length) return null;
  const byName = titles(lib);
  const current = pick(scripts, selected);
  return html`<nav class="ct-tabs" aria-label="Controllers">
    ${scripts.map((s) => html`<${Tab} key=${s.name} r=${r} s=${s} lib=${byName[s.name]} active=${s === current} />`)}
  </nav>`;
}

export function Controllers({ r, selected }) {
  const { lib } = useLibrary(r); // titles and descriptions; the script name until loaded
  if (!r.status) return html`<${Banner} tone="bad">The reactor process does not respond.<//>`;
  if (!r.status.joined) {
    return html`<${Banner} tone="info">This reactor has not been added to the experiment yet.
      <a href=${href('reactor', r.id, 'setup')}>Add it on the Setup tab</a>.<//>`;
  }
  const scripts = r.status.scripts || [];
  const byName = titles(lib);
  const current = pick(scripts, selected);
  const anyOn = scripts.some((s) => isActive(s));
  return html`<div class="stack ct">
    <div class="ct-top">
      <${Action} kind="danger" run=${() => post(`/reactors/${rid(r)}/all_off`)} done="All controllers off"
        title="Switch all controllers off and put all outputs in their safe state">All off<//>
      <span class="muted">${anyOn ? 'Switches every controller off and the outputs to their safe state.' : 'Nothing is on.'}</span>
    </div>
    ${current ? html`<${Panel} key=${current.name} r=${r} s=${current} lib=${byName[current.name]} />`
      : html`<p class="muted">No controllers attached.</p>`}
  </div>`;
}
