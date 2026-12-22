// The live state, fed by /api/v2/stream (crates/chibio-web/src/stream.rs):
// the manager's watch items (docs/design.md 7.8). The store
// keeps the keyed state as it comes (per device and for the system) and
// shows it in the shapes the pages read; it derives nothing beyond that.
//
// `reactors.value` maps device ID → reactor:
//   { id, entry, status, status_error,
//     vars: {name: {meta, value, experiment, updated}},
//     updates: [{seq, t_exp, t_real, name, value, experiment}], updatesEpoch, t_exp }
// `entry` is the supervisor's `system/reactor/<id>` (with the manager's
// `manager/name/<id>`); `status` the reactor's `status/…` keys; `vars` its
// `var/…` keys. `experiment` is the id of the experiment the value or row
// was written under, as the manager sends it (null: none, design.md 7.9).
// `updates` are the stored history rows (those with a `seq`) after a
// history's `last_seq`; `updatesEpoch` changes when they start again (then
// reload the history). Each change replaces the reactor object (and the map), so
// components that read a signal re-render.

import { signal, computed, batch } from './lib.js';
import { BASE } from './api.js';

/** 'connecting' | 'live' | 'lost' */
export const conn = signal('connecting');
export const health = signal(null);
export const healthError = signal(null);
export const reactors = signal({});
/** Device time (epoch ms) at `nowAt` (performance.now()). */
export const clock = signal({ now: null, at: 0 });
/** This stream connection's manual-control session id (null until the
 *  `session` event; a reconnect gets a new one). */
export const manualSession = signal(null);
/** Device ID → { held: [namespace], error } from the `manual` events. */
export const manualHeld = signal({});

/** Variable updates kept per reactor in the browser. */
const KEEP_UPDATES = 5000;

export const experiment = computed(() => health.value?.experiment ?? null);
export const timeStatus = computed(() => health.value?.time ?? null);

/** Reactors ordered by slot (absent ones last). */
export const reactorList = computed(() =>
  Object.values(reactors.value).sort((a, b) =>
    (a.entry.slot || 'Z').localeCompare(b.entry.slot || 'Z') || a.id.localeCompare(b.id)));

// --- the keyed state ----------------------------------------------------------

/** The system state: key → {value, meta, experiment}. */
let system = {};
/** Per device: { keys: {key → {value, meta, experiment}}, t_exp, updates, updatesEpoch }. */
let devices = {};
let datalogger = true;
let epochs = 0;

// A key set to null stays, with its metadata: it shows as "no value"
// (docs/datasink.md 1). `full`: the entries are the whole state, every key
// not listed is gone (a fresh cursor, or a `clear` removed keys); the
// metadata of a key that stays is kept, it comes only when it changes.
function apply(keys, entries, full) {
  const out = full ? {} : { ...keys };
  for (const e of entries) {
    out[e.key] = { value: e.value ?? null, meta: e.meta ?? keys[e.key]?.meta ?? null, experiment: e.experiment ?? null };
  }
  return out;
}

function under(keys, prefix) {
  const out = {};
  for (const [k, v] of Object.entries(keys)) if (k.startsWith(prefix)) out[k.slice(prefix.length)] = v.value;
  return out;
}

function device(id) {
  return devices[id] || (devices[id] = { keys: {}, t_exp: null, updates: [], updatesEpoch: ++epochs });
}

/** A variable's metadata as the pages read it (the `var/` key's metadata). */
function varMeta(name, m) {
  m = m || {};
  return {
    name,
    kind: m.direction ?? 'info',
    type: m.type,
    unit: m.unit,
    min: m.min,
    max: m.max,
    step: m.step,
    precision: m.precision,
    choices: m.choices || [],
    owner: m.owner ?? 'runtime',
    controlled_by: m.controlled_by,
    role: m.role,
    record: !!m.record,
    description: m.description,
    label: m.label,
    group: m.group,
    plot: m.plot,
    range: m.range,
    advanced: !!m.advanced,
    overview: !!m.overview,
    // The scripts' inputs are what the UI writes (`set_value`).
    writable: m.direction === 'input' || m.direction === 'bidirectional',
  };
}

function reactorOf(id) {
  const d = devices[id] || { keys: {}, t_exp: null, updates: [], updatesEpoch: 0 };
  const entry = { device_id: id, ...(system[`system/reactor/${id}`]?.value || {}) };
  const name = system[`manager/name/${id}`]?.value;
  if (name) entry.name = name;
  const st = under(d.keys, 'status/');
  // The supervisor's entry has the bare device state (`"ready"`); the
  // reactor's own `status/hal_state` the detail (`{state, reason}`).
  if (typeof entry.hal_state === 'string') {
    entry.hal_state = st.hal_state?.state === entry.hal_state ? st.hal_state : { state: entry.hal_state };
  }
  const known = Object.keys(d.keys).length > 0;
  let status = null;
  if (known) {
    // `status/stalled/<s>` exists (non-null) only while the script is wedged.
    const scripts = Object.entries(st).filter(([k, v]) => k.startsWith('script/') && v)
      .map(([k, v]) => ({ ...v, stalled: st[`stalled/${k.slice(7)}`] ?? null }));
    // The manager's join status (design.md 7.10): `experiment` while it
    // has confirmed a run of the device, `join_error` from a refused join,
    // resume or run until a later start succeeds.
    const join = system[`manager/join/${id}`]?.value || {};
    const joined = join.experiment != null;
    const run_state = st.paused ? { state: 'paused', reason: st.paused }
      : entry.run_state ?? { state: joined ? 'running' : 'idle' };
    status = {
      device_id: id, slot: st.slot ?? entry.slot, hal_state: st.hal_state, led_version: st.led_version,
      boot_epoch: st.boot_epoch, heater_lock: st.heater_lock ?? null, alerts: st.alerts || [],
      join_error: join.join_error ?? null, scripts, run_state, joined, t_exp: d.t_exp,
    };
  }
  const vars = {};
  for (const [k, v] of Object.entries(d.keys)) {
    if (!k.startsWith('var/')) continue;
    const n = k.slice(4);
    // A variable's sub-keys are not the variable: `var/od.spread/meta.record`
    // qualifies `var/od.spread` (design.md 7.14) and is read from the
    // variable's own metadata, not listed beside it.
    if (n.includes('/')) continue;
    vars[n] = { meta: varMeta(n, v.meta), value: v.value, experiment: v.experiment, updated: null };
  }
  return {
    id, entry, status,
    status_error: known ? null : { message: datalogger ? 'no state from this reactor yet' : 'the datalogger can\'t be reached' },
    vars, updates: d.updates, updatesEpoch: d.updatesEpoch, t_exp: d.t_exp,
  };
}

function systemView() {
  const s = under(system, '');
  const slots = Object.entries(s).filter(([k]) => k.startsWith('hal/slot/')).map(([, v]) => v);
  const counters = s['hal/counters'] || {};
  const halUp = s['hal/healthy'] !== undefined && (s['hal/bus'] || s['hal/watchdog'] || slots.length > 0);
  const hal = halUp ? {
    healthy: !!s['hal/healthy'],
    bus: { ...(s['hal/bus'] || {}), mux_resets: counters.mux_resets, transient_errors: counters.transient_errors, failed_bursts: counters.failed_bursts },
    watchdog: { ...(s['hal/watchdog'] || {}), kicks: counters.watchdog_kicks },
    slots,
  } : null;
  // A null `system/reactor/<id>` is no reactor.
  const reactorsList = Object.entries(s).filter(([k, v]) => k.startsWith('system/reactor/') && v != null).map(([, v]) => v);
  return {
    hal,
    hal_process: s['system/process/hal'] ?? null,
    processes: Object.fromEntries(Object.entries(s).filter(([k]) => k.startsWith('system/process/')).map(([k, v]) => [k.slice(15), v])),
    reactors: reactorsList,
    time: s['system/time'] ?? null,
    experiment: s['manager/experiment'] ?? null,
    alerts: alertsOf(system),
    datalogger,
  };
}

// A system key `<owner>/alert/<…>` is a warning while it is not null; its
// value says what is wrong (design.md 7.9). Every such key is shown the
// same way, whatever it is.
const ALERT_KEY = /^[^/]+\/alert\/./;

/** The set alerts: [{key, value}], ordered by key. */
function alertsOf(keys) {
  return Object.entries(keys).filter(([k, v]) => ALERT_KEY.test(k) && v.value != null)
    .map(([key, v]) => ({ key, value: v.value })).sort((a, b) => a.key.localeCompare(b.key));
}

/** Shows the keyed state (after a batch of items). */
function publish(changedDevices) {
  const rs = { ...reactors.value };
  const ids = new Set([...Object.keys(devices),
    ...Object.keys(system).filter((k) => k.startsWith('system/reactor/') && system[k].value != null).map((k) => k.slice(15))]);
  for (const id of Object.keys(rs)) if (!ids.has(id)) delete rs[id];
  for (const id of ids) if (changedDevices === null || changedDevices.has(id) || !rs[id]) rs[id] = reactorOf(id);
  reactors.value = rs;
  health.value = systemView();
}

// History rows as they come (each item's in (t_exp, seq) order; a later
// item may hold a row earlier than one already shown, design.md 7.8: the
// charts order their points by time when drawing). Only stored rows are
// kept: a row without a `seq` (an idle reactor's, one of another
// experiment) is only relayed, it is not part of the experiment's history
// and has no experiment time (design.md 7.8, "Numbers"); the current
// values come from the `state` items.
function historyRows(d, rows) {
  // (Plots show numbers: other values, null included, are skipped where
  // they are drawn.)
  const ups = rows.filter((h) => h.seq != null).map((h) => ({
    seq: h.seq, t_exp: h.t_exp, t_real: h.t_real, name: h.var, value: h.value ?? null, experiment: h.experiment ?? null,
  }));
  if (!ups.length) return;
  d.updates = d.updates.concat(ups).slice(-KEEP_UPDATES);
}

function onItems(items) {
  const changed = new Set();
  let sys = false;
  for (const it of items) {
    switch (it.kind) {
      case 'state': {
        const d = device(it.device);
        d.keys = apply(d.keys, it.entries, it.full);
        // The device's time as the manager sends it (the highest of its
        // checkpoints', G7; null while nothing it sent was stored).
        d.t_exp = it.t_exp ?? null;
        changed.add(it.device);
        break;
      }
      case 'system':
        system = apply(system, it.entries, it.full);
        sys = true;
        break;
      case 'history': {
        const d = device(it.device);
        const n = d.updates;
        historyRows(d, it.rows);
        if (d.updates !== n) changed.add(it.device);
        break;
      }
      case 'presence':
        if (it.presence === 'gone') {
          delete devices[it.device];
          changed.add(it.device);
        }
        break;
      case 'datalogger':
        datalogger = it.up;
        healthError.value = it.up ? null : { message: 'The datalogger can\'t be reached: the live data is stale.' };
        sys = true;
        break;
      default:
        // records, committed, connection: not shown live.
        break;
    }
  }
  // The system state names the reactors: every one may change.
  publish(sys ? null : changed);
}

const handlers = {
  session(d) {
    batch(() => {
      manualSession.value = d.session;
      manualHeld.value = {};
    });
  },
  manual(d) {
    manualHeld.value = { ...manualHeld.value, [d.device]: { held: d.held || [], error: d.error || null } };
  },
  reset() {
    system = {};
    // Histories reload (a new epoch per device).
    devices = {};
    batch(() => publish(null));
  },
  items(d) {
    batch(() => {
      if (d.now) clock.value = { now: d.now, at: performance.now() };
      onItems(d.items || []);
      if (healthError.value?.manager) healthError.value = null;
      conn.value = 'live';
    });
  },
  down(d) {
    batch(() => {
      if (d.now) clock.value = { now: d.now, at: performance.now() };
      healthError.value = { manager: true, message: `The manager can't be reached: ${d.error?.message || ''}` };
      conn.value = 'live';
    });
  },
};

let source = null;

/** Opens the stream (EventSource reconnects by itself). */
export function connect() {
  if (source) return;
  source = new EventSource(BASE + '/stream');
  for (const [name, f] of Object.entries(handlers)) {
    source.addEventListener(name, (ev) => {
      try {
        f(JSON.parse(ev.data));
      } catch (e) {
        console.error('stream event', name, e);
      }
    });
  }
  source.onerror = () => {
    conn.value = 'lost';
    manualSession.value = null;
  };
}

/** Device time now (ms), extrapolated from the last stream message. */
export function deviceNow() {
  const c = clock.peek();
  return c.now == null ? Date.now() : c.now + (performance.now() - c.at);
}

/** A reactor's experiment time (s) at its last checkpoint. Not
 *  extrapolated: when experiment time runs is the backend's business. */
export function tExpNow(r) {
  return r.t_exp ?? null;
}

/** The metadata of the variables with the key `overview`, by chart and name. */
export function overviewVars(r) {
  const key = (m) => m.plot || '~';
  return Object.values(r?.vars || {}).map((v) => v.meta).filter((m) => m.overview)
    .sort((a, b) => key(a).localeCompare(key(b)) || a.name.localeCompare(b.name));
}

/** The value of variable `name` of reactor `r`, or undefined. */
export function val(r, name) {
  return r?.vars?.[name]?.value;
}
