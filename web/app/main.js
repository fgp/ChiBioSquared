// Entry point: router, top bar, pages (docs/design.md, "The browser app").

import { html, render, signal, useEffect } from './lib.js';
import { connect, conn, health, healthError, experiment, timeStatus, deviceNow } from './store.js';
import { Toasts, Dialogs, Badge, Action, useTicker, openDialog, toast } from './ui.js';
import { post, describe } from './api.js';
import { duration } from './format.js';
import { Overview } from './pages/overview.js';
import { System } from './pages/system.js';
import { Reactors } from './pages/reactor.js';
import { Experiments, newExperimentDialog, endExperiment } from './pages/experiments.js';
import { ExperimentPage } from './pages/experiment.js';
import { Variables } from './pages/variables.js';

// --- routing (#/path/parts) --------------------------------------------------

export const route = signal(parse());

function parse() {
  const h = location.hash.replace(/^#\/?/, '');
  return h ? h.split('/').map(decodeURIComponent) : [];
}

window.addEventListener('hashchange', () => (route.value = parse()));

export function href(...parts) {
  return '#/' + parts.map(encodeURIComponent).join('/');
}

// --- top bar -------------------------------------------------------------------

function ClockState() {
  const t = timeStatus.value;
  if (!t) return null;
  if (t.trust === 'unconfirmed') {
    return html`<button class="btn warn small" onClick=${confirmTimeDialog}
        title="The device clock is not synchronised: the real times of the data are not known until it is (or confirmed).">
      Clock unconfirmed — confirm</button>`;
  }
  const label = t.trust === 'synced' ? 'Clock synced' : 'Clock confirmed';
  return html`<${Badge} tone="ok" title=${`${label} (${t.trust})`}>${label}<//>`;
}

export function confirmTimeDialog() {
  return openDialog('Confirm the time', (close) => {
    useTicker(1000);
    const browser = Date.now();
    const device = deviceNow();
    const diff = (browser - device) / 1000;
    return html`
      <p>The device clock is not synchronised. Confirm that this browser's time is correct;
        the device then uses it.</p>
      <dl class="kv">
        <dt>This browser</dt><dd>${new Date(browser).toLocaleString()}</dd>
        <dt>Device</dt><dd>${new Date(device).toLocaleString()}</dd>
        <dt>Difference</dt><dd>${Math.abs(diff) < 1 ? 'less than a second' : duration(Math.abs(diff)) + (diff > 0 ? ' (device behind)' : ' (device ahead)')}</dd>
      </dl>
      <div class="actions">
        <button class="btn" onClick=${() => close()}>Cancel</button>
        <${Action} kind="primary" run=${async () => {
          await post('/time/confirm', { now: Date.now() });
          toast('Time confirmed', 'ok');
          close(true);
        }}>Use this browser's time<//>
      </div>`;
  });
}

function SystemState() {
  const h = health.value;
  if (healthError.value) return html`<${Badge} tone="bad" title=${healthError.value.message}>${healthError.value.manager ? 'Manager unreachable' : 'Datalogger unreachable'}<//>`;
  if (!h) return null;
  const halOk = h.hal?.healthy;
  const procsDown = h.reactors.filter((r) => r.process.state !== 'running').length;
  if (!h.hal) return html`<a href=${href('system')}><${Badge} tone="bad">HAL down<//></a>`;
  if (!halOk || procsDown) return html`<a href=${href('system')}><${Badge} tone="warn">${!halOk ? 'HAL unhealthy' : `${procsDown} process(es) down`}<//></a>`;
  // Every set `<owner>/alert/<…>` key is a warning (design.md 7.9).
  const n = h.alerts.length;
  if (n) return html`<a href=${href('system')}><${Badge} tone="warn" title=${h.alerts.map((a) => a.key).join('\n')}>${n} warning${n === 1 ? '' : 's'}<//></a>`;
  return html`<a href=${href('system')}><${Badge} tone="ok">System OK<//></a>`;
}

function ExperimentState() {
  useTicker(10000);
  const e = experiment.value;
  if (!e) {
    return html`<span class="muted">No experiment</span>
      <button class="btn primary small" onClick=${newExperimentDialog}>New experiment</button>`;
  }
  const age = (deviceNow() - e.created) / 1000;
  return html`<a class="exp-name" href=${href('experiments')} title=${e.folder}>${e.name}</a>
    <span class="muted">${duration(age)}</span>
    <button class="btn small" onClick=${endExperiment}>End experiment</button>`;
}

function Connection() {
  const c = conn.value;
  if (c === 'live') return null;
  return html`<${Badge} tone=${c === 'lost' ? 'bad' : 'info'}>${c === 'lost' ? 'Connection lost — reconnecting…' : 'Connecting…'}<//>`;
}

function TopBar() {
  const r = route.value;
  const nav = (key, label) => html`<a class=${'nav ' + (r[0] === key || (!r[0] && key === '') ? 'active' : '')} href=${href(key)}>${label}</a>`;
  return html`<header class="topbar">
    <a class="brand" href="#/"><img src="app/icon.svg" alt="" />Chi.Bio</a>
    <nav>${nav('', 'Dashboard')}${nav('reactor', 'Reactors')}${nav('variables', 'Variables')}${nav('experiments', 'Experiments')}${nav('system', 'System')}</nav>
    <div class="topbar-exp"><${ExperimentState} /></div>
    <div class="topbar-state"><${Connection} /><${ClockState} /><${SystemState} /></div>
  </header>`;
}

// --- app -----------------------------------------------------------------------

function Page() {
  const [p, ...rest] = route.value;
  switch (p) {
    case undefined: case '': return html`<${Overview} />`;
    case 'variables': return html`<${Variables} />`;
    case 'system': return html`<${System} tab=${rest[0]} />`;
    case 'experiments': return rest[0] ? html`<${ExperimentPage} folder=${rest[0]} />` : html`<${Experiments} />`;
    case 'reactor': return html`<${Reactors} id=${rest[0]} tab=${rest[1]} sub=${rest[2]} />`;
    default: return html`<p>Unknown page. <a href="#/">Dashboard</a></p>`;
  }
}

function App() {
  useEffect(connect, []);
  if (conn.value === 'connecting' && !health.value) {
    return html`<${TopBar} /><main><p class="muted">Connecting to the Chi.Bio…</p></main><${Toasts} />`;
  }
  return html`<${TopBar} /><main><${Page} /></main><${Dialogs} /><${Toasts} />`;
}

window.addEventListener('unhandledrejection', (e) => toast(describe(e.reason), 'error'));
const root = document.getElementById('app');
root.textContent = '';
render(html`<${App} />`, root);
