/*
 * DICOM Gateway admin UI.
 *
 * Consumes the same Snapshot the observe endpoint sends the TUI: one `hello`
 * with the static configuration, then an incremental snapshot per second.
 *
 * Everything rendered here — peer AE titles, log messages, subscription
 * endpoints — originates outside the gateway, so every value reaches the DOM
 * through textContent and never through innerHTML.
 */

'use strict';

const LEVELS = ['trace', 'debug', 'info', 'warn', 'error'];
const MAX_LOGS = 1000;
const MAX_TRANSFERS = 200;
const RECONNECT_MS = 2000;

function meta(name) {
  const tag = document.querySelector(`meta[name="${name}"]`);
  return tag ? tag.content : '';
}

/** CSRF token and signed-in account, injected into the page by the server. */
const session = {
  get csrf() { return meta('csrf-token'); },
  get user() { return meta('admin-user'); },
};

const state = {
  hello: null,
  logSeq: 0,
  xferSeq: 0,
  logs: [],
  incoming: [],
  outgoing: [],
  transfersBySeq: new Map(),
  source: null,
  reconnectTimer: null,
};

// ── Small DOM helpers ───────────────────────────────────────────────────────

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function emptyRow(table, colspan, text) {
  const body = table.tBodies[0];
  clear(body);
  const tr = el('tr', 'empty');
  const td = el('td', null, text);
  td.colSpan = colspan;
  tr.appendChild(td);
  body.appendChild(tr);
}

function fmtTime(unixMs) {
  const d = new Date(unixMs);
  const p = (n, w) => String(n).padStart(w, '0');
  return `${p(d.getHours(), 2)}:${p(d.getMinutes(), 2)}:${p(d.getSeconds(), 2)}.${p(d.getMilliseconds(), 3)}`;
}

function fmtDuration(seconds) {
  seconds = Math.max(0, Math.floor(seconds));
  const d = Math.floor(seconds / 86400);
  const h = Math.floor((seconds % 86400) / 3600);
  const m = Math.floor((seconds % 3600) / 60);
  const s = seconds % 60;
  if (d) return `${d}d ${h}h ${m}m`;
  if (h) return `${h}h ${m}m ${s}s`;
  if (m) return `${m}m ${s}s`;
  return `${s}s`;
}

/** Middle-ellipsis, so the distinguishing tail of a UID stays visible. */
function shortenUid(uid, max) {
  if (!uid) return '—';
  if (uid.length <= max) return uid;
  const avail = max - 3;
  const left = Math.ceil(avail / 2);
  const right = avail - left;
  return `${uid.slice(0, left)}...${uid.slice(uid.length - right)}`;
}

function orDash(value) {
  return value === null || value === undefined || value === '' ? '—' : value;
}

/** Send the browser to the login page; the session is gone or never existed. */
function toLogin() {
  window.location.href = '/login';
}

/**
 * fetch(), with the CSRF token attached and an expired session handled once.
 *
 * Returns null when the caller should stop what it was doing because the page
 * is already navigating away.
 */
async function api(path, options = {}) {
  const headers = Object.assign({ 'X-CSRF-Token': session.csrf }, options.headers || {});
  const res = await fetch(path, Object.assign({}, options, { headers }));
  if (res.status === 401) {
    toLogin();
    return null;
  }
  return res;
}

// ── Connection ──────────────────────────────────────────────────────────────

function setStatus(kind, text) {
  const dot = document.getElementById('conn-dot');
  dot.className = `dot ${kind}`;
  document.getElementById('conn-text').textContent = text;
}

function connect() {
  if (state.source) state.source.close();

  const url = `/api/events?since_log_seq=${state.logSeq}&since_xfer_seq=${state.xferSeq}`;
  const source = new EventSource(url);
  state.source = source;

  source.addEventListener('hello', (ev) => {
    setStatus('live', 'live');
    state.hello = JSON.parse(ev.data);
    renderIdentity();
    renderConfig();
    loadSubscriptions();
  });

  source.addEventListener('snapshot', (ev) => {
    setStatus('live', 'live');
    applySnapshot(JSON.parse(ev.data));
  });

  source.addEventListener('error', async () => {
    // The feed also ends deliberately when the gateway shuts down or the
    // session expires, and EventSource reports all three the same way — it
    // cannot see a status code. A route that can settles which it was.
    setStatus('offline', 'reconnecting…');
    source.close();

    try {
      const res = await fetch('/api/hello');
      if (res.status === 401) {
        toLogin();
        return;
      }
    } catch (_) {
      /* the gateway is down; keep retrying below */
    }

    clearTimeout(state.reconnectTimer);
    state.reconnectTimer = setTimeout(connect, RECONNECT_MS);
  });
}

// ── Identity and configuration ──────────────────────────────────────────────

function renderIdentity() {
  const h = state.hello;
  document.getElementById('instance').textContent = h.cfg.config_name || h.instance;
  updateUptime();
}

function updateUptime() {
  const h = state.hello;
  if (!h) return;
  const uptime = fmtDuration(Date.now() / 1000 - h.started_unix);
  document.getElementById('identity-meta').textContent =
    `v${h.version} · pid ${h.pid} · up ${uptime}`;
}

/**
 * One box in the topology.
 *
 * Every box is drawn whether or not this instance uses it, so the picture has
 * the same shape everywhere and an operator can see at a glance which of the
 * three frontends and three backends this deployment actually runs. An unused
 * one is greyed and connects to nothing.
 *
 * `key` names it so the connector drawing can find its anchors; `active`
 * decides both the styling and whether a line ever reaches it.
 */
function box(key, role, title, active, tags, lines) {
  const node = el('div', active ? 'card' : 'card inactive');
  node.dataset.box = key;
  node.dataset.role = role;
  node.dataset.active = String(active);

  const head = el('div', 'card-title');
  head.appendChild(el('span', null, title));
  if (active) {
    for (const tag of tags) head.appendChild(el('span', `tag ${tag.kind}`, tag.text));
  }
  node.appendChild(head);

  if (active) {
    for (const line of lines) node.appendChild(el('div', 'card-line', line));
  } else {
    node.appendChild(el('div', 'card-line', 'not configured'));
  }

  // No counter on a box that cannot count anything: "0 ops" on something that
  // is not running reads as idle rather than as absent.
  const counter = active ? el('div', 'card-active', '') : null;
  if (counter) node.appendChild(counter);

  return { node, counter };
}

const counters = {};

function renderConfig() {
  const cfg = state.hello.cfg;

  const frontend = document.getElementById('frontend-cards');
  const backend = document.getElementById('backend-cards');
  clear(frontend);
  clear(backend);

  const fhirActive = Boolean(cfg.fhir_frontend_path || cfg.fhir_remote_endpoint);

  const scp = box('scp', 'frontend', 'DIMSE SCP', Boolean(cfg.dimse_scp),
    cfg.dimse_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [orDash(cfg.dimse_scp)]);
  counters.assoc = scp.counter;
  frontend.appendChild(scp.node);

  const dw = box('dicomweb-frontend', 'frontend', 'DICOMWeb server', Boolean(cfg.dicomweb_frontend),
    cfg.dicomweb_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [orDash(cfg.dicomweb_frontend), orDash(cfg.dicomweb_frontend_path)]);
  counters.http = dw.counter;
  frontend.appendChild(dw.node);

  const fhir = box('fhir', 'frontend', 'FHIR R4', fhirActive,
    cfg.dicomweb_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [
      cfg.fhir_frontend_path
        ? `local ${cfg.fhir_frontend_path}`
        : `remote → ${cfg.fhir_remote_endpoint}`,
      'Patient, ImagingStudy',
    ]);
  frontend.appendChild(fhir.node);

  const archive = box('archive', 'backend', 'Archive', Boolean(cfg.archive),
    cfg.auth_enabled ? [{ kind: 'jwt', text: 'JWT' }] : [],
    [orDash(cfg.archive)]);
  counters.archive = archive.counter;
  backend.appendChild(archive.node);

  const dwc = box('dicomweb-backend', 'backend', 'DICOMWeb client', Boolean(cfg.dicomweb_backend),
    [], [orDash(cfg.dicomweb_backend)]);
  counters.dwBackend = dwc.counter;
  backend.appendChild(dwc.node);

  const scu = box('dimse-scu', 'backend', 'DIMSE SCU', Boolean(cfg.dimse_scu),
    [], [orDash(cfg.dimse_scu)]);
  counters.scu = scu.counter;
  backend.appendChild(scu.node);

  renderTls(cfg.frontend_tls_cert);
  setTabAvailable('TLS', Boolean(cfg.frontend_tls_cert));
  setTabAvailable('Subscriptions', Boolean(cfg.archive));

  drawTopology();
}

// ── Topology connectors ─────────────────────────────────────────────────────
//
// The boxes are ordinary elements so their counters can keep updating; only the
// lines between them are SVG, drawn from the boxes' measured positions. That
// way a longer AE title or a wrapped path moves the line with it instead of
// leaving it pointing at where the box used to be.

/** Curve from a left box's right edge to a point, bending rather than cutting across. */
function bend(from, to) {
  const midway = (from.x + to.x) / 2;
  return `M ${from.x} ${from.y} C ${midway} ${from.y}, ${midway} ${to.y}, ${to.x} ${to.y}`;
}

function anchors(container) {
  const base = container.getBoundingClientRect();
  const out = {};
  // Inactive boxes are drawn but never wired: a line to something that is not
  // configured would claim a route this gateway does not have.
  for (const node of container.querySelectorAll('[data-box][data-active="true"]')) {
    const r = node.getBoundingClientRect();
    out[node.dataset.box] = {
      right: { x: r.right - base.left, y: r.top + r.height / 2 - base.top },
      left: { x: r.left - base.left, y: r.top + r.height / 2 - base.top },
    };
  }
  return { base, out };
}

function drawTopology() {
  const container = document.getElementById('topology');
  const svg = document.getElementById('topology-links');
  if (!container || !svg) return;

  const { base, out } = anchors(container);
  // A hidden tab measures as zero; the redraw on tab change handles it.
  if (base.width === 0) return;

  svg.setAttribute('viewBox', `0 0 ${base.width} ${base.height}`);
  svg.setAttribute('width', base.width);
  svg.setAttribute('height', base.height);
  svg.replaceChildren();

  const target = out['archive'] || out['dicomweb-backend'] || out['dimse-scu'];
  if (!target) return;

  const draw = (d, className) => {
    const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    path.setAttribute('d', d);
    path.setAttribute('class', className);
    svg.appendChild(path);
  };

  // The DICOM frontends share one route into the backend: they are two doors
  // into the same store, and drawing them as two independent arrows would
  // suggest two independent paths through the gateway.
  const dicom = ['scp', 'dicomweb-frontend'].map((k) => out[k]).filter(Boolean);

  if (dicom.length > 1) {
    const junction = {
      x: (dicom[0].right.x + target.left.x) / 2,
      y: dicom.reduce((sum, a) => sum + a.right.y, 0) / dicom.length,
    };
    for (const source of dicom) draw(bend(source.right, junction), 'link');
    draw(bend(junction, target.left), 'link');

    const dot = document.createElementNS('http://www.w3.org/2000/svg', 'circle');
    dot.setAttribute('cx', junction.x);
    dot.setAttribute('cy', junction.y);
    dot.setAttribute('r', 3.5);
    dot.setAttribute('class', 'link-junction');
    svg.appendChild(dot);
  } else if (dicom.length === 1) {
    draw(bend(dicom[0].right, target.left), 'link');
  }

  // FHIR reaches the archive on its own account rather than through the
  // DICOM path, so it gets its own line.
  if (out['fhir']) draw(bend(out['fhir'].right, target.left), 'link link-fhir');
}

/** Fill the TLS tab; whether it is reachable at all is `setTabAvailable`'s call. */
function renderTls(cert) {
  const fields = document.getElementById('tls-fields');
  clear(fields);
  if (!cert) return;

  const rows = [
    ['Certificate', cert.cert_path],
    ['Key', cert.key_path],
    ['Subject', cert.subject],
    ['Issuer', cert.issuer],
    ['Serial', cert.serial],
    ['Not before', cert.not_before],
    ['Not after', cert.not_after],
    ['SANs', cert.sans && cert.sans.length ? cert.sans.join(', ') : null],
    ['Parse error', cert.parse_error],
  ];

  for (const [label, value] of rows) {
    if (!value) continue;
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }
}

// ── Snapshot application ────────────────────────────────────────────────────

function applySnapshot(snap) {
  const previousLogSeq = state.logSeq;

  appendLogs(snap.logs, previousLogSeq);
  appendTransfers(snap.incoming, 'incoming');
  appendTransfers(snap.outgoing, 'outgoing');

  state.logSeq = snap.log_seq;
  state.xferSeq = snap.xfer_seq;

  renderAssocs(snap.scp_assocs);
  setCounter(counters.http, snap.http_active, 'req');
  setCounter(counters.scu, snap.scu_active, 'ops');
  setCounter(counters.dwBackend, snap.dw_backend_active, 'ops');
  setCounter(counters.archive, snap.archive_active, 'ops');
  setCounter(counters.assoc, snap.scp_assocs.length, 'assoc');
  updateUptime();
}

function setCounter(node, value, unit) {
  if (node) node.textContent = `${value} ${unit}`;
}

// ── Associations ────────────────────────────────────────────────────────────

function renderAssocs(assocs) {
  const table = document.getElementById('assoc-table');
  document.getElementById('assoc-count').textContent = assocs.length;

  if (!assocs.length) {
    emptyRow(table, 4, 'no open associations');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const a of assocs) {
    const tr = el('tr');
    tr.appendChild(el('td', null, orDash(a.peer_aet)));
    tr.appendChild(el('td', null, a.peer_addr));
    tr.appendChild(el('td', null, opLabel(a.op)));
    tr.appendChild(el('td', 'num', `${(a.age_ms / 1000).toFixed(1)}s`));
    body.appendChild(tr);
  }
}

function opLabel(op) {
  switch (op) {
    case 'c_find': return 'C-FIND';
    case 'c_get': return 'C-GET';
    case 'c_move': return 'C-MOVE';
    case 'c_store': return 'C-STORE';
    case 'c_echo': return 'C-ECHO';
    default: return '—';
  }
}

// ── Transfers ───────────────────────────────────────────────────────────────

function appendTransfers(entries, direction) {
  if (!entries.length) return;

  const list = state[direction];
  for (const entry of entries) {
    list.unshift(entry);
    state.transfersBySeq.set(`${direction}:${entry.seq}`, entry);
  }
  while (list.length > MAX_TRANSFERS) {
    const dropped = list.pop();
    state.transfersBySeq.delete(`${direction}:${dropped.seq}`);
  }
  renderTransfers();
}

/**
 * Both directions in one list, newest first.
 *
 * Incoming and outgoing are two halves of the same story — an instance arrives
 * and is forwarded — and reading them side by side meant comparing timestamps
 * across two tables.
 */
function renderTransfers() {
  const table = document.getElementById('transfer-table');
  const filter = document.getElementById('transfer-filter').value;

  const rows = [];
  if (filter !== 'out') {
    for (const entry of state.incoming) rows.push({ entry, direction: 'incoming' });
  }
  if (filter !== 'in') {
    for (const entry of state.outgoing) rows.push({ entry, direction: 'outgoing' });
  }
  rows.sort((a, b) => b.entry.unix_ms - a.entry.unix_ms);

  document.getElementById('transfer-count').textContent = rows.length;

  if (!rows.length) {
    emptyRow(table, 4, 'no transfers yet');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const { entry, direction } of rows) {
    const tr = el('tr');
    tr.dataset.key = `${direction}:${entry.seq}`;

    const time = el('td', 'col-time', fmtTime(entry.unix_ms));

    const dir = el('td', `col-dir ${direction}`, direction === 'incoming' ? '↓ in' : '↑ out');
    dir.title = direction;

    const uid = el('td', null, shortenUid(entry.sop_instance_uid, 40));
    uid.title = entry.sop_instance_uid;

    const peer = el('td', 'col-peer', orDash(entry.peer_aet || entry.peer_addr));
    peer.title = `${entry.peer_aet} ${entry.peer_addr}`.trim();

    tr.append(time, dir, uid, peer);
    body.appendChild(tr);
  }
}

async function showDetail(key) {
  const entry = state.transfersBySeq.get(key);
  if (!entry) return;

  const fields = document.getElementById('detail-fields');
  clear(fields);

  document.getElementById('detail-title').textContent =
    entry.incoming ? 'Incoming transfer' : 'Outgoing transfer';

  const rows = [
    ['SOP instance', entry.sop_instance_uid],
    ['Study UID', orDash(entry.study_instance_uid)],
    ['Series UID', orDash(entry.series_instance_uid)],
    ['SOP class', entry.sop_class_uid],
    ['Protocol', entry.protocol === 'dimse' ? 'DIMSE' : 'DICOMWeb'],
    [entry.incoming ? 'Source AE' : 'Destination AE', orDash(entry.peer_aet)],
    [entry.incoming ? 'Source address' : 'Destination address', orDash(entry.peer_addr)],
    ['Time', new Date(entry.unix_ms).toLocaleString()],
  ];

  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }

  document.getElementById('detail').hidden = false;

  // The SOP class dictionary stays on the server, so the page carries no copy
  // of it that could fall out of step with the gateway's own.
  if (entry.sop_class_uid) {
    try {
      const res = await api(`/api/sop-class?uid=${encodeURIComponent(entry.sop_class_uid)}`);
      if (!res || !res.ok) return;
      const answer = await res.json();
      if (!answer.name) return;
      const dds = fields.querySelectorAll('dd');
      if (dds[3]) dds[3].textContent = `${entry.sop_class_uid} (${answer.name})`;
    } catch (_) {
      /* the UID alone is still useful */
    }
  }
}

// ── Log ─────────────────────────────────────────────────────────────────────

function levelAllowed(level) {
  const min = document.getElementById('log-level').value;
  return LEVELS.indexOf(level) >= LEVELS.indexOf(min);
}

function appendLogs(lines, previousSeq) {
  if (!lines.length) return;

  // The service keeps a bounded ring buffer. A first line further along than
  // the cursor we asked from means the rest was overwritten before we read it,
  // and saying so is better than rendering a history with a silent hole in it.
  const gap = previousSeq > 0 && lines[0].seq > previousSeq + 1
    ? lines[0].seq - previousSeq - 1
    : 0;

  if (gap) state.logs.push({ gap });
  for (const line of lines) state.logs.push(line);
  while (state.logs.length > MAX_LOGS) state.logs.shift();

  const pane = document.getElementById('log');
  const follow = document.getElementById('log-follow').checked;

  if (gap) pane.appendChild(el('div', 'log-gap', `… ${gap} log lines dropped`));
  for (const line of lines) {
    if (!levelAllowed(line.level)) continue;
    pane.appendChild(logLine(line));
  }
  while (pane.childElementCount > MAX_LOGS) pane.removeChild(pane.firstChild);

  if (follow) pane.scrollTop = pane.scrollHeight;
}

function logLine(line) {
  const node = el('div', `log-line ${line.level}`);
  node.appendChild(el('span', 'ts', fmtTime(line.unix_ms)));
  node.appendChild(el('span', 'lvl', line.level.toUpperCase()));
  node.appendChild(el('span', 'msg', line.message));
  return node;
}

function rerenderLog() {
  const pane = document.getElementById('log');
  clear(pane);
  for (const entry of state.logs) {
    if (entry.gap) {
      pane.appendChild(el('div', 'log-gap', `… ${entry.gap} log lines dropped`));
    } else if (levelAllowed(entry.level)) {
      pane.appendChild(logLine(entry));
    }
  }
  pane.scrollTop = pane.scrollHeight;
}

// ── FHIR subscriptions ──────────────────────────────────────────────────────

async function loadSubscriptions() {
  if (!state.hello || !state.hello.cfg.archive) return;

  const table = document.getElementById('subs-table');
  let items;
  try {
    const res = await api('/api/subscriptions');
    if (!res) return;
    if (!res.ok) {
      emptyRow(table, 5, 'unavailable');
      return;
    }
    items = (await res.json()).items;
  } catch (_) {
    emptyRow(table, 5, 'unavailable');
    return;
  }

  document.getElementById('subs-count').textContent = items.length;
  if (!items.length) {
    emptyRow(table, 5, 'none');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const sub of items) {
    const tr = el('tr');
    tr.appendChild(el('td', null, sub.status));
    tr.appendChild(el('td', null, sub.criteria));
    tr.appendChild(el('td', null, sub.endpoint));
    tr.appendChild(el('td', null, orDash(sub.error_message || sub.reason)));

    const actions = el('td');
    if (state.hello.allow_control) {
      const button = el('button', null, 'delete');
      button.addEventListener('click', () => deleteSubscription(sub.id));
      actions.appendChild(button);
    }
    tr.appendChild(actions);
    body.appendChild(tr);
  }
}

async function deleteSubscription(id) {
  if (!window.confirm(`Delete subscription ${id}?`)) return;
  try {
    // api() attaches the CSRF token: a header no cross-origin form can set,
    // on a server that answers no preflight.
    const res = await api(`/api/subscriptions/${encodeURIComponent(id)}`, { method: 'DELETE' });
    if (!res) return;
    if (!res.ok && res.status !== 204) {
      const body = await res.json().catch(() => ({}));
      window.alert(body.error || `Delete failed (${res.status})`);
    }
  } catch (e) {
    window.alert(`Delete failed: ${e}`);
  }
  loadSubscriptions();
}

// ── Tabs ────────────────────────────────────────────────────────────────────
//
// Simpler than the configuration page's: nothing here depends on a mode being
// edited, only on what this instance actually has. A tab for something the
// instance does not have is disabled with its reason, rather than removed, so
// the page has the same shape whatever the deployment.

const tabs = Array.from(document.querySelectorAll('#tabs .tab'));
const panels = Array.from(document.querySelectorAll('[data-panel]'));

function selectTab(name) {
  for (const tab of tabs) {
    const current = tab.dataset.tab === name;
    tab.classList.toggle('current', current);
    tab.setAttribute('aria-selected', String(current));
  }
  for (const panel of panels) {
    panel.hidden = panel.dataset.panel !== name;
  }
  // A diagram measured while its tab was hidden has no size to work from.
  if (name === 'Overview') drawTopology();
}

function setTabAvailable(name, available) {
  const tab = tabs.find((t) => t.dataset.tab === name);
  if (!tab) return;
  tab.disabled = !available;
  if (!available && tab.dataset.reason) {
    tab.title = tab.dataset.reason;
  } else {
    tab.removeAttribute('title');
  }
  if (!available && tab.classList.contains('current')) selectTab('Overview');
}

// ── Resizable columns ───────────────────────────────────────────────────────
//
// A handle sits on the border between two headings, and dragging it moves that
// border. One column is marked `data-flex` and takes whatever width is left;
// dragging a border next to it resizes the fixed column on the other side, so
// the flexible one never needs a width of its own. Widths are remembered per
// browser — they are a matter of taste, not of this gateway's state.

const MIN_COLUMN = 48;
// Never squeeze the flexible column below this; it holds the UID.
const MIN_FLEX_COLUMN = 140;

function loadWidths(key) {
  try {
    return JSON.parse(localStorage.getItem(key) || '{}') || {};
  } catch (_) {
    return {};
  }
}

function saveWidths(key, widths) {
  try {
    localStorage.setItem(key, JSON.stringify(widths));
  } catch (_) {
    // Storage blocked or full: the widths simply do not survive a reload.
  }
}

function makeResizable(table, storageKey) {
  const cols = Array.from(table.querySelectorAll('colgroup col'));
  const heads = Array.from(table.tHead.rows[0].cells);
  const flex = cols.findIndex((col) => 'flex' in col.dataset);

  const saved = loadWidths(storageKey);
  cols.forEach((col, i) => {
    const width = saved[col.dataset.col];
    if (i !== flex && Number.isFinite(width)) col.style.width = `${width}px`;
  });

  const remember = () => {
    const widths = {};
    cols.forEach((col, i) => {
      if (i !== flex && col.style.width.endsWith('px')) {
        widths[col.dataset.col] = parseInt(col.style.width, 10);
      }
    });
    saveWidths(storageKey, widths);
  };

  // No handle after the last heading: its right edge is the table's.
  heads.slice(0, -1).forEach((th, border) => {
    const handle = el('span', 'col-resize');
    handle.title = 'Drag to resize · double-click to reset';
    th.appendChild(handle);

    handle.addEventListener('pointerdown', (ev) => {
      if (ev.button !== 0) return;
      ev.preventDefault();
      ev.stopPropagation();

      // The border between `border` and `border + 1`: move whichever side is
      // not the flexible column. Growing the right-hand column means dragging
      // left, hence the sign.
      const target = border === flex ? border + 1 : border;
      const sign = target === border ? 1 : -1;
      const col = cols[target];

      const startX = ev.clientX;
      const startWidth = heads[target].getBoundingClientRect().width;
      const flexWidth = flex >= 0 ? heads[flex].getBoundingClientRect().width : Infinity;
      const maxWidth = startWidth + Math.max(0, flexWidth - MIN_FLEX_COLUMN);

      handle.setPointerCapture(ev.pointerId);
      handle.classList.add('active');
      table.classList.add('resizing');

      const move = (e) => {
        const width = startWidth + sign * (e.clientX - startX);
        col.style.width = `${Math.round(Math.min(maxWidth, Math.max(MIN_COLUMN, width)))}px`;
      };
      const end = () => {
        handle.removeEventListener('pointermove', move);
        handle.classList.remove('active');
        table.classList.remove('resizing');
        remember();
      };
      handle.addEventListener('pointermove', move);
      handle.addEventListener('pointerup', end, { once: true });
      handle.addEventListener('pointercancel', end, { once: true });
    });

    // Clearing the inline width hands the column back to the stylesheet's
    // default, which is where the defaults live.
    handle.addEventListener('dblclick', (ev) => {
      ev.stopPropagation();
      for (const col of cols) col.style.width = '';
      saveWidths(storageKey, {});
    });

    // A click that ends a drag must not reach anything listening on the table.
    handle.addEventListener('click', (ev) => ev.stopPropagation());
  });
}

// ── Wiring ──────────────────────────────────────────────────────────────────

function init() {
  const logout = document.getElementById('logout');
  if (session.user) {
    logout.hidden = false;
    logout.textContent = `Sign out ${session.user}`;
    logout.addEventListener('click', async () => {
      await api('/logout', { method: 'POST' });
      toLogin();
    });
  }

  document.getElementById('log-level').addEventListener('change', rerenderLog);
  document.getElementById('transfer-filter').addEventListener('change', renderTransfers);

  for (const tab of tabs) {
    tab.addEventListener('click', () => {
      if (!tab.disabled) selectTab(tab.dataset.tab);
    });
  }

  makeResizable(document.getElementById('transfer-table'), 'dicom-gateway.transfer-columns');

  document.getElementById('transfer-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-key]');
    if (row) showDetail(row.dataset.key);
  });

  // The lines are measured from the boxes, so anything that moves them —
  // a window resize, a wrapped line of text — has to redraw them.
  window.addEventListener('resize', drawTopology);
  if (window.ResizeObserver) {
    new ResizeObserver(drawTopology).observe(document.getElementById('topology'));
  }

  const detail = document.getElementById('detail');
  document.getElementById('detail-close').addEventListener('click', () => {
    detail.hidden = true;
  });
  detail.addEventListener('click', (ev) => {
    if (ev.target === detail) detail.hidden = true;
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') detail.hidden = true;
  });

  document.getElementById('subs-reload').addEventListener('click', loadSubscriptions);

  setInterval(updateUptime, 1000);
  connect();
}

init();
