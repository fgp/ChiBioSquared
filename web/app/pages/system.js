// System page: sub-tabs on the left (#/system/<tab>): Health (warnings,
// HAL, slots, processes, clock, actions: the system state's set
// `<owner>/alert/…` keys, its `hal/…` and `system/…` keys), Default Settings (./defaults.js) and Log (./logs.js).
import { html, useState } from '../lib.js';
import { health, healthError, reactorList, deviceNow } from '../store.js';
import { Action, Badge, Banner, Card, KV, useTicker } from '../ui.js';
import { post } from '../api.js';
import { duration, dateTime, ago, num, reactorName, words } from '../format.js';
import { confirmTimeDialog, href } from '../main.js';
import { DefaultSettings } from './defaults.js';
import { LogView } from './logs.js';

function procBadge(p) {
  const s = p?.state;
  if (s === 'running') return html`<${Badge} tone="ok">running${p.pid ? ` (pid ${p.pid})` : ''}<//>`;
  if (s === 'starting') return html`<${Badge} tone="info">starting<//>`;
  if (s === 'restarting') {
    return html`<${Badge} tone="warn" title=${p.last_exit}>restarting (attempt ${p.attempt}, in ${num(p.next_in_s, 0)} s)<//>`;
  }
  if (s === 'stopped') return html`<${Badge} tone="bad">stopped<//>`;
  return html`<${Badge} tone="off">unknown<//>`;
}

function Hal({ h }) {
  if (!h.hal) {
    return html`<${Card} title="HAL"><${Banner} tone="bad">The HAL does not answer.<//>
      <${KV} rows=${[['Process', procBadge(h.hal_process)]]} /><//>`;
  }
  // (Only what the system state exports: `hal/healthy`, `hal/bus`,
  // `hal/watchdog`, `hal/slot/…`, `hal/counters`.)
  const x = h.hal, bus = x.bus || {}, wd = x.watchdog || {};
  const busTone = bus.state === 'ok' ? 'ok' : bus.state ? 'bad' : 'off';
  return html`<${Card} title="HAL" actions=${html`<${Badge} tone=${x.healthy ? 'ok' : 'bad'}>${x.healthy ? 'healthy' : 'unhealthy'}<//>`}>
    <${KV} rows=${[
      ['Bus', html`<${Badge} tone=${busTone}>${bus.state || '–'}<//>`],
      ['Bus counters', `mux resets ${bus.mux_resets ?? '–'}, transient errors ${bus.transient_errors ?? '–'}, failed bursts ${bus.failed_bursts ?? '–'}`],
      bus.unusable_for != null && ['Bus unusable for', duration(bus.unusable_for)],
      bus.last_error && ['Last bus error', bus.last_error],
      ['Watchdog', wd.enabled
        ? html`<${Badge} tone=${wd.kicking ? 'ok' : 'bad'}>${wd.kicking ? 'kicking' : 'not kicking'}<//> ${wd.kicks ?? 0} kicks`
        : html`<${Badge} tone="off">disabled<//>`],
      wd.stopped_reason && ['Watchdog stopped', String(wd.stopped_reason)],
    ]} /><//>`;
}

function Slots({ h }) {
  const names = {};
  for (const r of reactorList.value) names[r.id] = reactorName(r);
  const what = (c) => {
    switch (c?.content) {
      case 'empty': return html`<span class="muted">empty</span>`;
      case 'device': return html`<span class="sys-id">${c.device_id}</span>`;
      case 'duplicate': return html`<${Badge} tone="bad">duplicate ID<//> <span class="sys-id">${c.device_id}</span>`;
      case 'unidentified': return html`<${Badge} tone="warn">unidentified<//> <span class="muted">${c.detail || ''}</span>`;
      default: return html`<${Badge} tone="warn">${words(c?.content) || 'unknown'}<//>`;
    }
  };
  return html`<${Card} title="Slots"><div class="sys-scroll"><table class="table">
    <thead><tr><th>Slot</th><th>Content</th><th>Reactor</th><th></th></tr></thead>
    <tbody>${(h.hal?.slots || []).map((s) => html`<tr>
      <td><b>${s.slot}</b></td><td>${what(s.content)}</td>
      <td>${names[s.content?.device_id] || ''}</td>
      <td></td>
    </tr>`)}</tbody></table></div>
    ${!h.hal && html`<p class="muted">No slot information while the HAL is down.</p>`}<//>`;
}

function Processes({ h }) {
  const byId = Object.fromEntries(reactorList.value.map((r) => [r.id, r]));
  return html`<${Card} title="Processes"><div class="sys-scroll"><table class="table">
    <thead><tr><th>Process</th><th>State</th><th></th></tr></thead>
    <tbody>
      ${Object.entries(h.processes || {}).map(([n, p]) => html`<tr key=${n}><td>${words(n)}</td><td>${procBadge(p)}</td><td></td></tr>`)}
      ${(h.reactors || []).map((e) => {
        const r = byId[e.device_id];
        const name = r ? reactorName(r) : (e.name || (e.slot ? `Reactor ${e.slot}` : e.device_id));
        return html`<tr key=${e.device_id}><td>${name} <span class="muted">${e.slot || ''}</span></td><td>${procBadge(e.process)}</td>
          <td><${Action} small run=${() => post(`/reactors/${e.device_id}/restart`)}
            confirmTitle="Restart reactor process?" ok="Restart" done="Restart requested"
            confirmText=${`Restart the process of ${name}? Running scripts of this reactor stop and are restored afterwards.`}>Restart<//></td></tr>`;
      })}
    </tbody></table></div><//>`;
}

/** The set alerts (`<owner>/alert/<…>` keys, design.md 7.9): each key with
 *  its value as sent, whatever it is. */
function Warnings({ h }) {
  const text = (v) => (typeof v === 'string' ? v : JSON.stringify(v));
  return html`<${Card} title="Warnings" actions=${html`<${Badge} tone=${h.alerts.length ? 'warn' : 'ok'}>${h.alerts.length || 'none'}<//>`}>
    ${h.alerts.length
      ? html`<${KV} rows=${h.alerts.map((a) => [html`<code>${a.key}</code>`, text(a.value)])} />`
      : html`<p class="muted">No warnings.</p>`}<//>`;
}

function Clock({ h }) {
  useTicker(1000);
  const t = h.time;
  if (!t) return html`<${Card} title="Clock"><p class="muted">No clock information.</p><//>`;
  const unconfirmed = t.trust === 'unconfirmed';
  const lc = t.last_confirmation;
  return html`<${Card} title="Clock" actions=${html`<${Badge} tone=${unconfirmed ? 'warn' : 'ok'}>${t.trust}<//>`}>
    <${KV} rows=${[
      ['Device time', new Date(deviceNow()).toLocaleString()],
      ['NTP synchronised', html`<${Badge} tone=${t.ntp_synchronized ? 'ok' : 'off'}>${t.ntp_synchronized ? 'yes' : 'no'}<//>`],
      ['Last confirmation', lc ? `${ago(lc[0])} (${words(lc[1])})` : 'never'],
      t.unconfirmed_since && ['Unconfirmed since', dateTime(t.unconfirmed_since)],
    ]} />
    <div class="sys-actions"><button class="btn ${unconfirmed ? 'warn' : ''}" onClick=${confirmTimeDialog}>Confirm time</button></div><//>`;
}

function Actions({ h }) {
  const [res, setRes] = useState(null);
  const rs = reactorList.value;
  const faulted = rs.filter((r) => r.entry?.hal_state?.state === 'faulted');
  const locked = rs.filter((r) => r.status?.heater_lock);
  return html`<${Card} title="Actions"><div class="stack">
    <div>
      <${Action} run=${async () => setRes(await post('/rescan'))}
        title="Scan all slots for reactors (can take up to 35 s)">Rescan slots<//>
      <span class="muted sys-hint"> Can take up to 35 s.</span>
      ${res?.slots && html`<div class="muted">Found ${res.slots.filter((s) => s.content?.content === 'device').length} reactor(s).</div>`}
    </div>
    ${faulted.map((r) => html`<div class="row" key=${r.id}>
      <span>${reactorName(r)}: <${Badge} tone="bad">faulted<//></span>
      <${Action} run=${() => post(`/reactors/${r.id}/reset_fault`)} done="Fault reset">Reset fault<//></div>`)}
    ${locked.map((r) => html`<div class="row" key=${r.id}>
      <span>${reactorName(r)}: <${Badge} tone="bad">heater locked${r.status.heater_lock.reason?.kind ? ` (${words(r.status.heater_lock.reason.kind)})` : ''}<//></span>
      <${Action} kind="danger" run=${() => post(`/reactors/${r.id}/reset_heater_lock`)}
        confirmTitle="Reset heater lock?" ok="Reset heater lock" done="Heater lock reset"
        confirmText="The heater was locked out after a safety event (for example over-temperature). Resetting the lock allows heating again. Only do this once you know the cause and the vessel is safe.">Reset heater lock<//></div>`)}
    ${faulted.length === 0 && locked.length === 0 && html`<span class="muted">No faults or heater locks.</span>`}
  </div><//>`;
}

const TABS = [
  ['health', 'Health'],
  ['defaults', 'Default Settings'],
  ['log', 'Log'],
];

/** The System tab: its sub-tabs on the left, the selected one next to them. */
export function System({ tab }) {
  const t = TABS.some(([k]) => k === tab) ? tab : 'health';
  const body = t === 'defaults' ? html`<${DefaultSettings} />` : t === 'log' ? html`<${LogView} />` : html`<${Health} />`;
  return html`<div class="rs">
    <div class="rs-side"><nav class="rs-tabs" aria-label="System">
      ${TABS.map(([k, label]) => html`<a key=${k} class=${'rs-tab ' + (k === t ? 'active' : '')}
          href=${href('system', k)} aria-current=${k === t ? 'page' : undefined}>${label}</a>`)}
    </nav></div>
    <div class="stack"><h1>${TABS.find(([k]) => k === t)[1]}</h1>${body}</div>
  </div>`;
}

function Health() {
  const h = health.value;
  const err = healthError.value;
  if (!h) {
    return err ? html`<${Banner} tone="bad">${err.message || String(err)}<//>` : html`<p class="muted">Loading…</p>`;
  }
  return html`<div class="stack sys-page">
    ${err && html`<${Banner} tone="bad">${err.message || String(err)}<//>`}
    ${!h.hal && html`<${Banner} tone="bad">The HAL is down: no hardware access, no slot information.<//>`}
    <div class="grid sys-grid">
      <${Warnings} h=${h} />
      <${Hal} h=${h} />
      <${Clock} h=${h} />
      <${Slots} h=${h} />
      <${Processes} h=${h} />
      <${Actions} h=${h} />
    </div>
  </div>`;
}
