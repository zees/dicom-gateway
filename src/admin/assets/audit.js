/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
// The Audit page (plan 44): search the audit repository, open one record,
// verify the hash chain. Every value from the log goes into the page as
// text, never as markup: the log holds what other systems sent.

const csrf = document.getElementById('csrf').value;

const el = (id) => document.getElementById(id);

async function api(path, options = {}) {
  const res = await fetch(path, { method: options.method || 'GET', headers: { 'X-CSRF-Token': csrf } });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `${res.status} ${res.statusText}`);
  return data;
}

function node(tag, props = {}, ...children) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'class') n.className = v;
    else if (k === 'text') n.textContent = v;
    else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
    else if (v !== undefined && v !== null && v !== false) n.setAttribute(k, v === true ? '' : v);
  }
  for (const c of children) if (c !== null && c !== undefined) n.append(c);
  return n;
}

function showNotice(text, kind) {
  const n = el('notice');
  n.textContent = text;
  n.className = `banner ${kind || ''}`;
  n.hidden = !text;
}

// ── Codes ───────────────────────────────────────────────────────────────────

// DICOM audit event IDs (PS3.15 A.5.3), as the repository stores them.
const EVENTS = {
  '110100^DCM': 'Application Activity',
  '110101^DCM': 'Audit Log Used',
  '110102^DCM': 'Begin Transferring',
  '110103^DCM': 'Instances Accessed',
  '110104^DCM': 'Instances Transferred',
  '110110^DCM': 'Patient Record',
  '110112^DCM': 'Query',
  '110113^DCM': 'Security Alert',
  '110114^DCM': 'User Authentication',
};
const ACTIONS = { C: 'Create', R: 'Read', U: 'Update', D: 'Delete', E: 'Execute' };
const OUTCOMES = { 0: 'Success', 4: 'Minor failure', 8: 'Serious failure', 12: 'Major failure' };
const ROLES = { '110150^DCM': 'Application', '110151^DCM': 'Launcher', '110152^DCM': 'Destination', '110153^DCM': 'Source' };
const OBJECT_TYPES = {
  '2^RFC-3881': 'Patient',
  '110180^DCM': 'Study',
  '110181^DCM': 'SOP Class',
  '110182^DCM': 'Node',
  '12^RFC-3881': 'URI',
};

const label = (table, code) => (code === null || code === undefined ? '' : table[code] || code);
const when = (ms) => (ms === null || ms === undefined ? '' : new Date(ms).toLocaleString());

for (const [code, name] of Object.entries(EVENTS)) {
  el('q-event').append(node('option', { value: code, text: name }));
}

// ── Search ──────────────────────────────────────────────────────────────────

let next = null;   // `before` of the following page
let shown = 0;

function query(before) {
  const p = new URLSearchParams();
  const time = (id) => {
    const v = el(id).value;
    return v ? String(new Date(v).getTime()) : '';
  };
  const add = (key, value) => { if (value) p.set(key, value); };
  add('from', time('q-from'));
  add('to', time('q-to'));
  add('event', el('q-event').value);
  add('outcome', el('q-outcome').value);
  for (const key of ['user', 'patient', 'study', 'source', 'origin']) add(key, el(`q-${key}`).value.trim());
  if (el('q-unparsed').checked) p.set('parse_error', 'true');
  if (before) p.set('before', String(before));
  return p.toString();
}

function row(r) {
  const outcome = node('td', { text: label(OUTCOMES, r.outcome) });
  if (r.outcome) outcome.className = 'error';
  const event = r.parse_error ? `(not parsed) ${r.format}` : label(EVENTS, r.event_id);
  return node('tr', { 'data-seq': r.seq, onclick: () => open(r.seq) },
    node('td', { text: when(r.event_time ?? r.received_at) }),
    node('td', { text: event }),
    node('td', { text: label(ACTIONS, r.action) }),
    outcome,
    node('td', { text: r.requestor || '' }),
    node('td', { class: 'mono', text: r.patients || '' }),
    node('td', { text: r.source_id || r.origin }),
    node('td', { class: 'num', text: String(r.seq) }));
}

async function search(more) {
  try {
    const data = await api(`api/audit/records?${query(more ? next : null)}`);
    const body = el('audit-table').tBodies[0];
    if (!more) {
      body.replaceChildren();
      shown = 0;
    }
    for (const r of data.records) body.append(row(r));
    shown += data.records.length;
    if (shown === 0) body.append(node('tr', { class: 'empty' }, node('td', { colspan: 8, text: 'No records match.' })));
    next = data.next;
    el('older').hidden = !next;
    el('count').textContent = `${shown}${next ? '+' : ''}`;
    showNotice('');
  } catch (e) {
    el('audit-table').tBodies[0].replaceChildren(
      node('tr', { class: 'empty' }, node('td', { colspan: 8, text: 'Not available.' })));
    showNotice(e.message, 'error');
  }
}

el('search').addEventListener('submit', (ev) => { ev.preventDefault(); search(false); });
el('search').addEventListener('reset', () => setTimeout(() => search(false)));
el('older').addEventListener('click', () => search(true));

// ── One record ──────────────────────────────────────────────────────────────

// The XML with a line break between elements, for reading.
function readable(raw) {
  const start = raw.indexOf('<AuditMessage');
  if (start < 0) return raw;
  return `${raw.slice(0, start)}\n${raw.slice(start).replace(/></g, '>\n<')}`;
}

async function open(seq) {
  try {
    const r = await api(`api/audit/records/${seq}`);
    const s = r.summary;
    el('detail-title').textContent = `#${s.seq} ${label(EVENTS, s.event_id) || s.format}`;
    const types = r.event_types.map((t) => t.split('^')[0]).join(', ');
    el('detail-meta').textContent = [
      `event time ${when(s.event_time)}`,
      `received ${when(s.received_at)} from ${s.origin} (${s.transport})`,
      r.origin_subject ? `certificate ${r.origin_subject}` : '',
      types ? `type ${types}` : '',
      r.site_id ? `site ${r.site_id}` : '',
      s.parse_error ? `not parsed: ${s.parse_error}` : '',
      r.truncated ? 'truncated' : '',
    ].filter(Boolean).join(' · ');
    el('detail-participants').tBodies[0].replaceChildren(...r.participants.map((p) => node('tr', {},
      node('td', { text: p.user_id || '' }),
      node('td', { text: p.alt_user_id || '' }),
      node('td', { text: p.user_name || '' }),
      node('td', { text: label(ROLES, p.role) }),
      node('td', { text: p.is_requestor ? 'yes' : '' }),
      node('td', { text: p.net_access_point || '' }))));
    el('detail-objects').tBodies[0].replaceChildren(...r.objects.map((o) => node('tr', {},
      node('td', { class: 'mono', text: o.id || '' }),
      node('td', { text: label(OBJECT_TYPES, o.id_type) }),
      node('td', { text: o.name || '' }))));
    el('detail-raw').textContent = readable(r.raw);
    el('detail').hidden = false;
  } catch (e) {
    showNotice(`Cannot open record ${seq}: ${e.message}`, 'error');
  }
}

el('detail-close').addEventListener('click', () => { el('detail').hidden = true; });
document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Escape') el('detail').hidden = true;
});

// ── Chain ───────────────────────────────────────────────────────────────────

function showCheck(check) {
  const banner = el('chain');
  if (!check) {
    banner.hidden = true;
    return;
  }
  const scope = check.full ? 'whole chain' : 'newest records';
  if (check.broken_at) {
    banner.textContent = `The audit chain is broken at record ${check.broken_at}: ${check.reason}. ` +
      'Records were changed or removed outside the gateway.';
    banner.className = 'banner error';
  } else {
    banner.textContent = `Chain verified (${scope}, ${check.checked} records) ${when(check.at)}.`;
    banner.className = 'banner ok';
  }
  banner.hidden = false;
}

// ── Forwarding ──────────────────────────────────────────────────────────────

function showForwarding(f) {
  const banner = el('forwarding');
  if (!f) {
    banner.hidden = true;
    return;
  }
  const backlog = f.backlog_bytes ? `, ${f.backlog_bytes} bytes waiting in the spool` : '';
  const oversized = f.oversized ? `, ${f.oversized} too large for UDP` : '';
  if (f.connected || (!f.last_error && !f.backlog_bytes)) {
    banner.textContent = `Forwarding to ${f.target}: ${f.sent} messages sent since the start${backlog}${oversized}.`;
    banner.className = 'banner ok';
  } else {
    banner.textContent = `Forwarding to ${f.target} is failing: ${f.last_error || 'not connected'}` +
      `${backlog}${oversized}. Messages are kept and sent once it is reachable.`;
    banner.className = 'banner error';
  }
  banner.hidden = false;
}

// ── Receiving ───────────────────────────────────────────────────────────────

// Other systems sending to this repository (plan 44 part B). A sender row
// filters the search to what it sent.
function showReceiving(r) {
  const panel = el('receiving');
  if (!r) {
    panel.hidden = true;
    return;
  }
  const listening = [r.listen_tls && `TLS on ${r.listen_tls}`, r.listen_udp && `UDP on ${r.listen_udp}`].filter(Boolean);
  const notes = [
    `Listening for audit messages: ${listening.join(', ')}.`,
    r.dropped_udp ? `${r.dropped_udp} UDP messages dropped because the repository was behind.` : '',
    r.refused ? `${r.refused} connections or messages refused from outside allowed_networks.` : '',
    r.sources.length ? 'Click a sender to search what it sent.' : 'Nothing received since the start.',
  ];
  el('receiving-summary').textContent = notes.filter(Boolean).join(' ');
  el('receiving-table').tBodies[0].replaceChildren(...r.sources.map((s) => {
    const parse = node('td', { class: 'num', text: String(s.parse_errors) });
    if (s.parse_errors) parse.className = 'num error';
    const dropped = node('td', { class: 'num', text: String(s.dropped) });
    if (s.dropped) dropped.className = 'num error';
    return node('tr', {
      onclick: () => {
        el('q-origin').value = s.source;
        search(false);
      },
    },
    node('td', { class: 'mono', text: s.source }),
    node('td', { text: s.subject || '' }),
    node('td', { text: s.transport.toUpperCase() }),
    node('td', { class: 'num', text: String(s.last_hour) }),
    node('td', { class: 'num', text: String(s.total) }),
    parse,
    dropped,
    node('td', { text: when(s.last_seen) }));
  }));
  panel.hidden = false;
}

el('verify').addEventListener('click', async () => {
  const button = el('verify');
  button.disabled = true;
  button.textContent = 'Verifying…';
  try {
    const { check } = await fetch('api/audit/verify', { method: 'POST', headers: { 'X-CSRF-Token': csrf } })
      .then(async (res) => {
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || `${res.status} ${res.statusText}`);
        return data;
      });
    showCheck(check);
  } catch (e) {
    showNotice(`Cannot verify: ${e.message}`, 'error');
  } finally {
    button.disabled = false;
    button.textContent = 'Verify chain';
  }
});

// ── Sign out ────────────────────────────────────────────────────────────────

const logout = el('logout');
if (logout.dataset.user) {
  logout.hidden = false;
  logout.textContent = `Sign out ${logout.dataset.user}`;
  logout.addEventListener('click', async () => {
    await fetch('logout', { method: 'POST', headers: { 'X-CSRF-Token': csrf } });
    location.href = 'login';
  });
}

api('api/audit/verify').then((data) => {
  showCheck(data.check);
  showForwarding(data.forwarding);
  showReceiving(data.receiving);
}).catch(() => {});
search(false);
