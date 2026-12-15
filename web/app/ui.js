// Small shared components: buttons with async actions, toasts, dialogs,
// badges, cards.

import { html, signal, useState, useEffect, useRef } from './lib.js';
import { describe } from './api.js';
import { num } from './format.js';

// --- toasts ----------------------------------------------------------------

export const toasts = signal([]);
let toastId = 0;

/** Shows a message for a while. kind: 'error' | 'ok' | 'info'. */
export function toast(message, kind = 'info', ms = kind === 'error' ? 8000 : 3000) {
  const id = ++toastId;
  toasts.value = [...toasts.value, { id, message, kind }];
  setTimeout(() => (toasts.value = toasts.value.filter((t) => t.id !== id)), ms);
}

export function Toasts() {
  return html`<div class="toasts" role="status" aria-live="polite">
    ${toasts.value.map((t) => html`<div key=${t.id} class="toast ${t.kind}"
        onClick=${() => (toasts.value = toasts.value.filter((x) => x.id !== t.id))}>${t.message}</div>`)}
  </div>`;
}

// --- dialogs ---------------------------------------------------------------

const dialog = signal(null);

/**
 * Opens a dialog; resolves with the value passed to `close` (undefined if
 * cancelled). `body(close)` renders the content.
 */
export function openDialog(title, body, opts = {}) {
  return new Promise((resolve) => {
    dialog.value = {
      title, body, wide: opts.wide,
      close: (v) => { dialog.value = null; resolve(v); },
    };
  });
}

/** A yes/no question; resolves true if confirmed. */
export function confirm(title, text, { ok = 'OK', danger = false } = {}) {
  return openDialog(title, (close) => html`
    <p>${text}</p>
    <div class="actions">
      <button class="btn" onClick=${() => close(false)}>Cancel</button>
      <button class="btn ${danger ? 'danger' : 'primary'}" onClick=${() => close(true)} autofocus>${ok}</button>
    </div>`).then((v) => v === true);
}

/**
 * A dialog for what cannot be undone: the action runs only once `phrase` is
 * typed. Resolves true if it succeeded.
 */
export function confirmTyped(title, { body, phrase, ok, run }) {
  return openDialog(title, (close) => html`<${TypedConfirm} ...${{ body, phrase, ok, run, close }} />`).then((v) => v === true);
}

function TypedConfirm({ body, phrase, ok, run, close }) {
  const [text, setText] = useState('');
  const matches = text.trim().toLowerCase() === phrase;
  return html`${body}
    <label class="field"><span>Type "<strong>${phrase}</strong>" to confirm</span>
      <input type="text" value=${text} autofocus autocomplete="off" autocapitalize="off" spellcheck=${false}
        onInput=${(e) => setText(e.target.value)} />
    </label>
    <div class="actions">
      <button class="btn" onClick=${() => close(false)}>Cancel</button>
      <${Action} kind="danger" disabled=${!matches} run=${async () => { await run(); close(true); }}>${ok}<//>
    </div>`;
}

export function Dialogs() {
  const d = dialog.value;
  const ref = useRef();
  useEffect(() => {
    if (!d) return;
    const onKey = (e) => e.key === 'Escape' && d.close(undefined);
    window.addEventListener('keydown', onKey);
    ref.current?.querySelector('[autofocus]')?.focus();
    return () => window.removeEventListener('keydown', onKey);
  }, [d]);
  if (!d) return null;
  return html`<div class="overlay" onClick=${(e) => e.target === e.currentTarget && d.close(undefined)}>
    <div class="dialog ${d.wide ? 'wide' : ''}" role="dialog" aria-modal="true" aria-label=${d.title} ref=${ref}>
      <h2>${d.title}</h2>
      ${d.body(d.close)}
    </div>
  </div>`;
}

// --- inputs ----------------------------------------------------------------

/**
 * The text of an input bound to a live value `v`. `text` is null while the
 * input shows `v`. While the user types, `edit(text)` keeps their text,
 * whatever the live stream brings. After a write, `sent(stored)` shows the
 * stored value until the live value changes: the stream brings it up to a
 * poll interval later, and dropping the text right away would show the old
 * value in between.
 */
export function useDraft(v) {
  const [d, setD] = useState(null); // { text, sent }
  const live = useRef(v);
  live.current = v;
  useEffect(() => setD((x) => (x && x.sent ? null : x)), [v]);
  return {
    text: d ? d.text : null,
    edit: (text) => setD({ text, sent: false }),
    sent: (stored) => setD(stored === live.current ? null : { text: String(stored), sent: true }),
    reset: () => setD(null),
  };
}

// --- buttons ---------------------------------------------------------------

/**
 * A button running an async action: disabled while it runs, errors shown
 * as a toast (the server's message as is). `confirmText` asks first.
 */
export function Action({ run, children, kind = '', disabled, title, confirmText, confirmTitle, ok, done, small }) {
  const [busy, setBusy] = useState(false);
  const click = async () => {
    if (confirmText && !(await confirm(confirmTitle || 'Are you sure?', confirmText, { ok: ok || 'OK', danger: kind === 'danger' }))) return;
    setBusy(true);
    try {
      await run();
      if (done) toast(done, 'ok');
    } catch (e) {
      toast(describe(e), 'error');
    } finally {
      setBusy(false);
    }
  };
  return html`<button class="btn ${kind} ${small ? 'small' : ''} ${busy ? 'busy' : ''}"
      disabled=${disabled || busy} title=${title} onClick=${click}>${children}</button>`;
}

// --- display ---------------------------------------------------------------

/** tone: 'ok' | 'warn' | 'bad' | 'info' | 'off' */
export function Badge({ tone = 'off', children, title }) {
  return html`<span class="badge ${tone}" title=${title}>${children}</span>`;
}

export function Banner({ tone = 'warn', children }) {
  return html`<div class="banner ${tone}">${children}</div>`;
}

export function Card({ title, actions, children, class: cls = '' }) {
  return html`<section class="card ${cls}">
    ${(title || actions) && html`<header><h3>${title}</h3><div class="card-actions">${actions}</div></header>`}
    <div class="card-body">${children}</div>
  </section>`;
}

/** Key–value rows: [[label, value], …]. */
export function KV({ rows }) {
  return html`<dl class="kv">${rows.filter(Boolean).map(([k, v]) => html`<dt>${k}</dt><dd>${v}</dd>`)}</dl>`;
}

/** A big number with label and unit. */
export function Metric({ label, value, unit, tone, title }) {
  return html`<div class="metric ${tone || ''}" title=${title}>
    <div class="metric-value">${value}${unit && html`<span class="unit">${unit}</span>`}</div>
    <div class="metric-label">${label}</div>
  </div>`;
}

/** The value of a variable, with metadata `m`. */
export function VarMetric({ m, value }) {
  const v = typeof value === 'boolean' ? (value ? 'yes' : 'no')
    : typeof value !== 'number' ? value
    : num(value, m.precision ?? (m.type === 'int' ? 0 : 2));
  if (m.type === 'string') return v ? html`<span class="muted">${m.label || m.name}: ${v}</span>` : null;
  return html`<${Metric} label=${m.label || m.name} value=${v ?? '–'} unit=${m.unit && m.unit !== m.label ? m.unit : ''} title=${m.description} />`;
}

/** Re-renders every `ms` (for clocks and ages). */
export function useTicker(ms = 1000) {
  const [, set] = useState(0);
  useEffect(() => {
    const t = setInterval(() => set((x) => x + 1), ms);
    return () => clearInterval(t);
  }, [ms]);
}
