// Backend states, shown as they are (no derived summary such as "Regulating":
// the UI holds no business logic, see CLAUDE.md). This module only reads
// fields and picks a colour per backend value.

import { html } from './lib.js';
import { Badge } from './ui.js';
import { words } from './format.js';

/** The script status of `name`, if attached. */
export function script(r, name) {
  return r.status?.scripts?.find((s) => s.name === name);
}

/** Whether a script is switched on: the backend's script states other than
 *  inactive and loaded (for the on/off switch). */
export function isActive(s) {
  if (!s) return false;
  const st = s.state?.state;
  return st !== 'inactive' && st !== 'loaded';
}

/** A script's state as shown: "on" for the switched-on states (idle,
 *  in a handler), else the backend's name. */
export function scriptLabel(st) {
  return st === 'idle' || st === 'in_handler' ? 'on' : words(st || 'unknown');
}

/** The backend's state in detail (for a tooltip). */
function scriptDetail(s) {
  const st = s.state || {};
  return st.state === 'in_handler' ? `running ${st.handler}` : words(st.state || 'unknown');
}

/** The script's state as a badge (the backend's state in the tooltip). */
export function ScriptBadge({ s }) {
  const tone = s.last_error ? 'warn' : isActive(s) ? 'ok' : 'off';
  return html`<${Badge} tone=${tone} title=${scriptDetail(s)}>${scriptLabel(s.state?.state)}<//>`;
}

const TONE = {
  ready: 'ok', absent: 'bad', faulted: 'bad',
  idle: 'off', joined: 'info', paused: 'warn', waiting_for_reactor: 'warn',
};

/** The reactor's states as badges: process, device (HAL) and run state. */
export function StateBadges({ r }) {
  if (!r.status) {
    return html`<${Badge} tone="bad" title=${r.status_error?.message}>process not responding<//>`;
  }
  const hal = r.entry?.hal_state;
  const rs = r.status.run_state;
  const halDetail = hal?.reason ? (hal.reason.kind || JSON.stringify(hal.reason)) : '';
  const rsDetail = rs?.reason || rs?.error || (rs?.resume_pending ? 'resume pending' : '');
  return html`
    ${hal && html`<${Badge} tone=${TONE[hal.state] || 'off'} title=${halDetail}>device: ${words(hal.state)}${halDetail ? ` (${words(halDetail)})` : ''}<//>`}
    ${rs && html`<${Badge} tone=${TONE[rs.state] || 'off'} title=${rsDetail}>${words(rs.state)}${rsDetail ? `: ${rsDetail}` : ''}<//>`}`;
}

/** Attached scripts with their backend state: [{name, state, on, lastRunFailed, error}]; the error is the backend's diagnostic
 *  "last run failed" (cleared by the next successful run; the script stays active).. */
export function scriptStates(r) {
  return (r.status?.scripts || []).map((s) => ({
    name: s.name,
    state: s.state?.state,
    on: isActive(s),
    lastRunFailed: !!s.last_error,
    error: s.last_error?.message,
  }));
}

/** The script monitor's `status/stalled/<s>` (a text, set while the script
 *  is wedged) as shown. */
export function stalledText(v) {
  return typeof v === 'string' ? v : JSON.stringify(v);
}
