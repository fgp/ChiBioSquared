// One experiment, past or current: the reactors that joined, their scripts and
// all variables as last saved.
import { html, useState, useEffect } from '../lib.js';
import { BASE, get, describe } from '../api.js';
import { Badge, Banner, Card, KV } from '../ui.js';
import { dateTime, duration, num } from '../format.js';
import { DownloadData, deleteExperiment, deviceLabel } from './experiments.js';
import { href } from '../main.js';

const OFF_BY = {
  user: 'switched off',
  self: 'switched itself off',
  resume: 'off after a restart',
  experiment_end: 'experiment ended',
};

function shown(value, meta) {
  if (typeof value === 'boolean') return value ? 'yes' : 'no';
  if (value === null || value === undefined || value === '') return '–';
  if (typeof value === 'object') return JSON.stringify(value);
  const text = typeof value === 'number' && !Number.isInteger(value) ? num(value, meta?.precision ?? 3) : String(value);
  return meta?.unit ? `${text} ${meta.unit}` : text;
}

function Run({ run, current }) {
  // Both times: experiment time always, real time where the backend
  // could translate it.
  const at = (x) => (x.t_real != null ? dateTime(x.t_real) : `at ${duration(x.t_exp)}`);
  const took = run.off && run.off.t_exp - run.on.t_exp;
  const end = run.off ? `${at(run.off)} (${duration(took)}, ${OFF_BY[run.off_by] || 'off'})`
    : current ? 'still on' : 'end not recorded';
  return html`<li>${at(run.on)} – ${end}</li>`;
}

const own = (name) => name.slice(name.indexOf('.') + 1);

// The script's text is not in the experiment state: it is fetched from the
// experiment's copy of the library when the section is opened (with a
// warning line on top if the file differs from the one copied).
function Source({ folder, script }) {
  const [text, setText] = useState(null);
  const url = `${BASE}/experiments/${encodeURIComponent(folder)}/scripts/${script.path.split('/').map(encodeURIComponent).join('/')}`;
  const load = (e) => {
    if (e.target.open && text === null) {
      fetch(url).then((r) => r.text()).then(setText, (err) => setText(`// ${err}`));
    }
  };
  return html`<details onToggle=${load}><summary>Source</summary>
    <p class="muted"><a href=${url} target="_blank">${script.path}</a></p>
    <pre class="source">${text ?? '…'}</pre></details>`;
}

function Script({ script, current, folder }) {
  const settings = script.variables.filter((v) => v.meta?.writable && !v.meta.advanced);
  const others = script.variables.filter((v) => !settings.includes(v));
  const state = Object.entries(script.state);
  const on = script.runs.length > 0;
  return html`<section class="exp-script">
    <h4>${script.title} ${!on && html`<${Badge}>never on<//>`}</h4>
    ${script.description && html`<p class="muted">${script.description}</p>`}
    ${on && html`<ul class="runs">${script.runs.map((r) => html`<${Run} run=${r} current=${current} />`)}</ul>`}
    ${settings.length > 0 && html`<${KV} rows=${settings.map((v) => [
      html`<span title=${v.name}>${v.meta.group ? `${v.meta.group}: ` : ''}${v.meta.label || own(v.name)}</span>`, shown(v.value, v.meta)])} />`}
    ${others.length > 0 && html`<details><summary>Other variables (${others.length})</summary>
      <${KV} rows=${others.map((v) => [html`<code title=${v.meta?.description}>${v.name}</code>`, shown(v.value, v.meta)])} /></details>`}
    ${state.length > 0 && html`<details><summary>Internal state (${state.length})</summary>
      <${KV} rows=${state.map(([k, v]) => [html`<code>${k}</code>`, shown(v)])} /></details>`}
    <${Source} folder=${folder} script=${script} />
  </section>`;
}

function Reactor({ exp, reactor }) {
  const vars = Object.entries(reactor.variables);
  return html`<${Card} title=${deviceLabel(exp, reactor.device)}>
    <p class="muted">${reactor.saved_at != null ? `Values as saved ${dateTime(reactor.saved_at)}`
      : reactor.saved_at_exp != null ? `Values as saved at ${duration(reactor.saved_at_exp)}` : 'No values saved'}</p>
    ${reactor.scripts.map((s) => html`<${Script} key=${s.name} script=${s} current=${exp.current} folder=${exp.folder} />`)}
    ${vars.length > 0 && html`<details><summary>Device variables (${vars.length})</summary>
      <${KV} rows=${vars.map(([k, v]) => [html`<code>${k}</code>`, shown(v)])} /></details>`}
  <//>`;
}

export function ExperimentPage({ folder }) {
  const [state, setState] = useState(null);
  const [error, setError] = useState(null);
  useEffect(() => {
    let gone = false;
    setState(null);
    setError(null);
    get(`/experiments/${encodeURIComponent(folder)}/state`)
      .then((s) => gone || setState(s), (e) => gone || setError(describe(e)));
    return () => { gone = true; };
  }, [folder]);
  const exp = state?.experiment;
  return html`<div class="experiments stack">
    <div><a href=${href('experiments')}>← Experiments</a></div>
    ${error && html`<${Banner} tone="bad">Could not load the experiment: ${error}<//>`}
    ${!state && !error && html`<p class="muted">Loading…</p>`}
    ${exp && html`<h1>${exp.name} ${exp.current && html`<${Badge} tone="ok">current<//>`}</h1>
      <${KV} rows=${[
        ['Created', dateTime(exp.created)],
        ['Ended', exp.ended ? `${dateTime(exp.ended)} (${duration((exp.ended - exp.created) / 1000)})` : exp.current ? '–' : 'not recorded'],
        ['Folder', html`<code>${exp.folder}</code>`],
        exp.notes && ['Notes', html`<div class="notes-text">${exp.notes}</div>`],
        exp.devices.length > 0 && ['Data', html`<${DownloadData} exp=${exp} />`],
        !exp.current && ['Delete', html`<button class="btn small danger" onClick=${async () => {
          if (await deleteExperiment(exp)) location.hash = href('experiments');
        }}>Delete experiment</button>`],
      ]} />
      ${state.reactors.length === 0 && html`<p class="muted">No reactor joined this experiment.</p>`}
      ${state.reactors.map((r) => html`<${Reactor} key=${r.device} exp=${exp} reactor=${r} />`)}`}
  </div>`;
}
