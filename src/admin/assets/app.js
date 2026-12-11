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
  window.location.href = 'login';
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

  const url = `api/events?since_log_seq=${state.logSeq}&since_xfer_seq=${state.xferSeq}`;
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
      const res = await fetch('api/hello');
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
  // The heading is the configured name, rendered by the server; the file name
  // then moves into the meta line. Without a name the heading is the file.
  const meta = document.getElementById('identity-meta');
  if (!meta.dataset.configFile) {
    document.getElementById('instance').textContent = state.hello.cfg.config_name || state.hello.instance;
  }
  updateUptime();
}

function updateUptime() {
  const h = state.hello;
  if (!h) return;
  const uptime = fmtDuration(Date.now() / 1000 - h.started_unix);
  const meta = document.getElementById('identity-meta');
  const file = meta.dataset.configFile ? `${meta.dataset.configFile} · ` : '';
  meta.textContent = `${file}v${h.version} · pid ${h.pid} · up ${uptime}`;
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

/**
 * The archive browser's URL, or null when it is not served.
 *
 * It listens on a port of its own, plain HTTP. A wildcard bind address is not
 * somewhere to point a browser, so the host this page was loaded from stands in.
 */
function archiveBrowserUrl() {
  const meta = document.querySelector('meta[name="archive-browser"]');
  const addr = meta && meta.content;
  if (!addr) return null;
  const split = addr.lastIndexOf(':');
  let host = addr.slice(0, split);
  const port = addr.slice(split + 1);
  if (host === '0.0.0.0' || host === '[::]') {
    host = location.hostname;
  }
  return `http://${host}:${port}/`;
}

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
  document.getElementById('http-requests').hidden = !cfg.dicomweb_frontend;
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
  const browserUrl = archiveBrowserUrl();
  if (cfg.archive && browserUrl) {
    const line = el('div', 'card-line');
    const link = el('a', 'link', 'Archive browser →');
    link.href = browserUrl;
    link.target = '_blank';
    link.rel = 'noopener';
    line.appendChild(link);
    archive.node.insertBefore(line, archive.counter);
  }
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
  setTabAvailable('SOP Classes', Boolean(cfg.sop_classes_learned || cfg.sop_classes_negotiation));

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

  assocLive.open = snap.scp_assocs;
  assocLive.closed = snap.closed_scp_assocs || [];
  if (panelShown('Associations')) renderAssocs();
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

//
// Two sources, joined by association id: the live feed's inbound associations
// (open, and closed within 5 minutes, with the operation they carried), and
// the performance recorder's closed ones in both directions (with setup,
// counts and outcome, the last 500 kept). The recorder's rows come from
// /api/perf, polled while this tab is open as while the Performance tab is.

// The live feed lists closed associations for this long.
const RECENT_ASSOC_MS = 5 * 60 * 1000;

const assocLive = { open: [], closed: [] };

function panelShown(name) {
  const panel = document.querySelector(`[data-panel="${name}"]`);
  return Boolean(panel) && !panel.hidden;
}

/** The gateway's wall clock now, as far as the last performance report tells. */
function gatewayNow() {
  return Date.now() + perf.clockOffset;
}

/** Open ones first, newest first; then closed ones, most recently closed first. */
function assocRows() {
  const now = gatewayNow();
  const openIds = new Set(assocLive.open.map((a) => a.id));
  const recorded = new Set(perf.assocs.map((r) => r.assoc_id));
  const live = new Map(assocLive.closed.map((c) => [c.id, c]));

  const open = assocLive.open.map((a) => ({
    id: a.id, open: true, direction: 'in', purpose: '',
    peer_aet: a.peer_aet, peer_addr: a.peer_addr, op: a.op,
    start: now - a.age_ms, end: null, total_us: a.age_ms * 1000, record: null,
  }));
  const closed = perf.assocs
    .filter((r) => !openIds.has(r.assoc_id))
    .map((r) => ({
      id: r.assoc_id, open: false, direction: r.direction, purpose: r.purpose,
      peer_aet: r.peer_aet, peer_addr: r.peer_addr, op: live.has(r.assoc_id) ? live.get(r.assoc_id).op : null,
      start: r.unix_ms, end: r.unix_ms + r.total_us / 1000, total_us: r.total_us, record: r,
    }));
  // Closed since the last report, or from before a reset of the measurements.
  for (const c of assocLive.closed) {
    if (recorded.has(c.id)) continue;
    const end = now - c.closed_ago_ms;
    closed.push({
      id: c.id, open: false, direction: 'in', purpose: '',
      peer_aet: c.peer_aet, peer_addr: c.peer_addr, op: c.op,
      start: end - c.duration_ms, end, total_us: c.duration_ms * 1000, record: null,
    });
  }
  open.sort((a, b) => b.start - a.start);
  closed.sort((a, b) => b.end - a.end);
  return open.concat(closed);
}

function renderAssocs() {
  const table = document.getElementById('assoc-table');
  const direction = document.getElementById('assoc-direction').value;
  const recent = document.getElementById('assoc-window').value === 'recent';
  const now = gatewayNow();
  const rows = assocRows().filter((a) => (direction === 'all' || a.direction === direction)
    && (a.open || !recent || now - a.end <= RECENT_ASSOC_MS));

  const openCount = rows.filter((a) => a.open).length;
  const closedCount = rows.length - openCount;
  document.getElementById('assoc-count').textContent =
    closedCount ? `${openCount} open · ${closedCount} closed` : openCount;
  document.getElementById('assoc-note').textContent = recent
    ? 'Closed associations are listed for 5 minutes; "all held" shows the last '
      + `${MAX_PERF_ASSOCS} the gateway keeps.`
    : `The last ${MAX_PERF_ASSOCS} closed associations the gateway keeps; a reset on the Performance tab clears them.`;

  if (!rows.length) {
    emptyRow(table, 11, recent ? 'no associations in the last 5 minutes' : 'no associations held');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const a of rows) body.appendChild(assocRow(a, now));
}

function assocRow(a, now) {
  const r = a.record;
  const tr = el('tr', a.open ? null : 'closed');
  tr.dataset.id = a.id;
  let state;
  if (a.open) {
    state = el('td', null, 'open');
  } else {
    const ago = `${formatAgo(Math.max(0, now - a.end))} ago`;
    state = r ? el('td', `outcome ${r.outcome}`, `${outcomeLabel(r.outcome)} · ${ago}`) : el('td', null, `closed ${ago}`);
  }
  tr.append(
    el('td', 'col-time', fmtStamp(a.start)),
    directionCell(a.direction, a.purpose),
    el('td', null, orDash(a.peer_aet)),
    el('td', null, a.peer_addr),
    el('td', null, a.op ? opLabel(a.op) : '—'),
    numCell(fmtUs(a.total_us)),
    numCell(r ? fmtUs(r.setup_us) : '—'),
    numCell(r ? r.ops : '—'),
    numCell(r ? r.instances || '—' : '—'),
    numCell(r ? fmtBytes(r.bytes) : '—'),
    state,
  );
  return tr;
}

function formatAgo(ms) {
  const secs = Math.floor(ms / 1000);
  return secs < 60 ? `${secs}s` : `${Math.floor(secs / 60)}m ${secs % 60}s`;
}

const CONTEXT_RESULTS = {
  accepted: 'accepted',
  user_rejection: 'rejected by the gateway',
  no_reason: 'rejected (no reason)',
  abstract_syntax_not_supported: 'abstract syntax not supported',
  transfer_syntaxes_not_supported: 'no transfer syntax supported',
};

/**
 * The negotiation, fetched on demand — it is too large to ride every
 * snapshot, and kept only for inbound associations listed by the live feed —
 * together with the timing the performance recorder filed at the close.
 */
async function showAssocDetail(id) {
  const record = perf.assocs.find((r) => r.assoc_id === id) || null;
  let a = null;
  if (!record || record.direction === 'in') {
    try {
      const res = await api(`api/assocs/${encodeURIComponent(id)}`);
      if (!res) return;
      if (res.ok) a = await res.json();
    } catch (_) {
      if (!record) {
        showDetailMessage('Association', 'Could not load the association.');
        return;
      }
    }
  }
  if (!a && !record) {
    showDetailMessage('Association', 'This association is no longer listed.');
    return;
  }

  const outbound = record && record.direction === 'out';
  const peerAet = a ? a.peer_aet : record.peer_aet;
  const peerAddr = a ? a.peer_addr : record.peer_addr;
  const fields = resetDetailModal(`Association · ${peerAet || peerAddr}`, true);
  const n = a && a.negotiation;

  let stateText;
  if (a && a.open) stateText = 'open';
  else if (record) stateText = `${outcomeLabel(record.outcome)} · closed ${formatAgo(Math.max(0, gatewayNow() - record.unix_ms - record.total_us / 1000))} ago`;
  else stateText = `closed ${formatAgo(a.closed_ago_ms)} ago`;
  const purpose = outbound && ASSOC_PURPOSE[record.purpose];

  const rows = [
    ['State', stateText],
    ['Direction', outbound ? `↑ out${purpose ? ` · ${purpose[1]}` : ''}` : '↓ in · opened by the peer'],
    [outbound ? 'Called AE' : 'Calling AE', orDash(peerAet)],
  ];
  if (!outbound) rows.push(['Called AE', n ? orDash(n.called_aet) : '—']);
  rows.push(['Address', peerAddr]);
  if (record) {
    rows.push(
      ['Started', fmtStamp(record.unix_ms)],
      ['Duration', fmtUs(record.total_us)],
      ['Setup', record.setup_us === null ? 'never established' : fmtUs(record.setup_us)],
    );
  } else {
    rows.push([a.open ? 'Open for' : 'Duration', fmtUs(a.duration_ms * 1000)]);
  }
  if (a) {
    rows.push(['Operations', a.ops ? `${a.ops} · ${a.open ? 'current' : 'last'}: ${opLabel(a.op)}` : '0']);
  } else {
    rows.push([outbound ? 'C-STOREs or operations' : 'Operations', String(record.ops)]);
  }
  if (record) {
    rows.push(['Instances', record.instances || '—'], ['Size', fmtBytes(record.bytes)]);
  }
  if (n) {
    rows.push(
      ['TLS', n.tls ? 'yes' : 'no'],
      ['Max PDU', `peer ${fmtPdu(n.requestor_max_pdu)} · gateway ${fmtPdu(n.acceptor_max_pdu)}`],
    );
    if (n.user_identity) rows.push(['User identity', n.user_identity]);
  } else if (a) {
    rows.push(['Negotiation', 'never completed']);
  } else if (!outbound) {
    rows.push(['Negotiation', 'no longer held: kept for 5 minutes after the association closes']);
  }
  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }

  if (n) {
    const box = document.getElementById('detail-contexts');
    const accepted = n.contexts.filter((c) => c.result === 'accepted');
    const rejected = n.contexts.filter((c) => c.result !== 'accepted');
    box.appendChild(contextTable(`Accepted presentation contexts (${accepted.length})`, 'Transfer syntax', accepted,
      (c) => uidCell(c.transfer_syntax_name, c.transfer_syntax)));
    if (rejected.length) {
      box.appendChild(contextTable(`Rejected presentation contexts (${rejected.length})`, 'Reason', rejected,
        (c) => el('td', null, CONTEXT_RESULTS[c.result] || c.result)));
    }
    if (n.roles.length) box.appendChild(roleTable(n.roles));
    box.hidden = false;
  }
  document.getElementById('detail').hidden = false;
}

/** 0 is the protocol's "no limit". */
function fmtPdu(n) {
  return n ? `${n.toLocaleString()} bytes` : 'unlimited';
}

function contextTable(caption, lastHeading, contexts, lastCell) {
  const wrap = el('div');
  wrap.appendChild(el('h4', null, caption));
  const table = el('table', 'ctx-table');
  const head = el('tr');
  head.append(el('th', 'num', 'ID'), el('th', null, 'Abstract syntax'), el('th', null, lastHeading));
  table.appendChild(el('thead')).appendChild(head);
  const body = table.appendChild(el('tbody'));
  for (const c of contexts) {
    const tr = el('tr');
    tr.append(el('td', 'num', c.id), uidCell(c.abstract_syntax_name, c.abstract_syntax), lastCell(c));
    body.appendChild(tr);
  }
  wrap.appendChild(table);
  return wrap;
}

function roleTable(roles) {
  const wrap = el('div');
  wrap.appendChild(el('h4', null, `SCP/SCU role selection, as confirmed (${roles.length})`));
  const table = el('table', 'ctx-table');
  const head = el('tr');
  head.append(el('th', null, 'SOP class'), el('th', null, 'Peer as SCU'), el('th', null, 'Peer as SCP'));
  table.appendChild(el('thead')).appendChild(head);
  const body = table.appendChild(el('tbody'));
  for (const r of roles) {
    const tr = el('tr');
    tr.append(uidCell(r.name, r.uid), el('td', null, r.scu ? 'yes' : 'no'), el('td', null, r.scp ? 'yes' : 'no'));
    body.appendChild(tr);
  }
  wrap.appendChild(table);
  return wrap;
}

/** A UID's standard name with the UID beneath it, or the bare UID. */
function uidCell(name, uid) {
  const td = el('td', null, name || uid || '—');
  if (name) td.appendChild(el('span', 'sop-uid', uid));
  return td;
}

/** Clears the detail modal for a new view and returns its field list. */
function resetDetailModal(title, wide) {
  document.getElementById('detail-title').textContent = title;
  document.getElementById('detail-breakdown').hidden = true;
  const contexts = document.getElementById('detail-contexts');
  clear(contexts);
  contexts.hidden = true;
  const requests = document.getElementById('detail-requests');
  clear(requests);
  requests.hidden = true;
  perf.detailSeq = null;
  document.querySelector('#detail .modal-box').classList.toggle('wide', wide);
  const fields = document.getElementById('detail-fields');
  clear(fields);
  return fields;
}

function showDetailMessage(title, text) {
  const fields = resetDetailModal(title, false);
  fields.appendChild(el('dt', null, 'Details'));
  fields.appendChild(el('dd', null, text));
  document.getElementById('detail').hidden = false;
}

// ── HTTP requests ───────────────────────────────────────────────────────────
//
// From /api/http-requests, polled only while the Associations tab is open: a
// viewer opening a study sends hundreds of requests, too many to ride the live
// feed that every open page receives.

const HTTP_POLL_MS = 1000;

const httpRequests = { timer: null, loading: false };

/** Only a gateway with a DICOMweb frontend has requests to list. */
function httpRequestsShown() {
  return !document.getElementById('http-requests').hidden;
}

function setHttpRequestsPolling(on) {
  clearInterval(httpRequests.timer);
  httpRequests.timer = null;
  if (!on) return;
  loadHttpRequests();
  httpRequests.timer = setInterval(loadHttpRequests, HTTP_POLL_MS);
}

async function loadHttpRequests() {
  if (httpRequests.loading || document.hidden || !httpRequestsShown()) return;
  httpRequests.loading = true;
  try {
    const res = await api('api/http-requests');
    if (!res || !res.ok) return;
    renderHttpRequests(await res.json());
  } catch (_) {
    // the live feed already shows that the gateway is unreachable
  } finally {
    httpRequests.loading = false;
  }
}

function renderHttpRequests(list) {
  const table = document.getElementById('http-table');
  document.getElementById('http-count').textContent =
    list.finished ? `${list.open} open · ${list.finished} finished` : list.open;

  if (!list.requests.length) {
    emptyRow(table, 7, 'no requests in the last 5 minutes');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const r of list.requests) body.appendChild(httpRow(r));
}

function httpRow(r) {
  const tr = el('tr', r.ended_ago_ms === null ? null : 'closed');
  tr.dataset.id = r.id;
  tr.appendChild(el('td', null, r.kind));
  const request = el('td', null, `${r.method} ${r.path}`);
  request.title = `${r.method} ${r.path}${r.user_agent ? `\n${r.user_agent}` : ''}`;
  tr.appendChild(request);
  tr.appendChild(el('td', null, orDash(r.peer_addr)));
  tr.appendChild(httpStatusCell(r.status));
  tr.appendChild(el('td', 'num', fmtMs(r.duration_ms)));
  tr.appendChild(el('td', 'num', fmtBytes(r.bytes)));
  const failed = r.state === 'aborted' || r.state === 'failed';
  tr.appendChild(el('td', failed ? 'status-warn' : null, httpStateText(r)));
  return tr;
}

function httpStatusCell(status) {
  let className = 'num';
  if (status >= 500 || status === 401 || status === 403) className += ' status-error';
  else if (status >= 400) className += ' status-warn';
  return el('td', className, status === null ? '—' : status);
}

function httpStateText(r) {
  switch (r.state) {
    case 'handling': return 'handling';
    case 'sending': return 'sending response';
    case 'complete': return `done ${formatAgo(r.ended_ago_ms)} ago`;
    case 'aborted': return `client left ${formatAgo(r.ended_ago_ms)} ago`;
    case 'failed': return `failed ${formatAgo(r.ended_ago_ms)} ago`;
    default: return r.state;
  }
}

function fmtMs(ms) {
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`;
}

const EXPLICIT_VR_LE = '1.2.840.10008.1.2.1';

/** Fetched on demand, like an association's negotiation. */
async function showHttpRequestDetail(id) {
  let r;
  try {
    const res = await api(`api/http-requests/${encodeURIComponent(id)}`);
    if (!res) return;
    if (!res.ok) {
      showDetailMessage('HTTP request', 'This request is no longer listed.');
      return;
    }
    r = await res.json();
  } catch (_) {
    showDetailMessage('HTTP request', 'Could not load the request.');
    return;
  }

  const fields = resetDetailModal(`HTTP request · ${r.kind}`, true);
  const rows = [
    ['State', httpStateText(r)],
    ['Request', `${r.method} ${r.path}`],
    ['Address', orDash(r.peer_addr)],
    ['Protocol', r.version],
    ['User agent', orDash(r.user_agent)],
    ['Authorization', r.authorization ? `${r.authorization} (credential not kept)` : 'none'],
    ['Status', r.status === null ? '— (handler still running)' : r.status],
    ['Headers after', r.headers_ms === null ? '—' : fmtMs(r.headers_ms)],
    [r.ended_ago_ms === null ? 'Open for' : 'Duration', fmtMs(r.duration_ms)],
    ['Body sent', fmtBytes(r.bytes)],
  ];
  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }

  const box = document.getElementById('detail-contexts');
  box.appendChild(r.accept.length
    ? mediaTable(`Asked for · Accept (${r.accept.length})`, r.accept, true)
    : captionNote('Asked for · Accept', 'No Accept header: the client takes what the gateway sends by default.'));
  if (r.request_content) {
    box.appendChild(mediaTable('Sent · request Content-Type', [r.request_content], false));
  }
  if (r.response_content) {
    box.appendChild(mediaTable('Answered with · response Content-Type', [r.response_content], false));
  }
  if (r.query.length) {
    box.appendChild(pairTable(`Query parameters (${r.query.length})`, ['Name', 'Value'],
      r.query.map((p) => [p.name, p.value === null ? '(withheld: may identify a patient)' : p.value])));
  }
  box.appendChild(headerTable('Request headers', r.request_headers));
  if (r.status !== null) box.appendChild(headerTable('Response headers', r.response_headers));
  box.hidden = false;
  document.getElementById('detail').hidden = false;
}

/** `accept` marks the client's proposals, which carry q-values and defaults. */
function mediaTable(caption, ranges, accept) {
  const headings = ['Media type', 'Part type', 'Transfer syntax'];
  if (accept) headings.push('q');
  return pairTable(caption, headings, ranges.map((m) => {
    const row = [m.media_type, orDash(m.part_type), transferSyntaxCell(m, accept)];
    if (accept) row.push(m.q || '1');
    return row;
  }));
}

/**
 * In `Accept`, PS3.18 defaults an unqualified `application/dicom` to Explicit
 * VR Little Endian. Elsewhere an absent parameter says nothing: each part
 * carries its own transfer syntax.
 */
function transferSyntaxCell(m, accept) {
  if (m.transfer_syntax === '*') return 'any';
  if (m.transfer_syntax) return uidCell(m.transfer_syntax_name, m.transfer_syntax);
  const dicom = m.media_type === 'application/dicom' || m.part_type === 'application/dicom';
  if (!dicom) return '—';
  return accept ? uidCell('not given: Explicit VR Little Endian', EXPLICIT_VR_LE) : 'not stated: per part';
}

function headerTable(caption, headers) {
  if (!headers.length) return captionNote(caption, 'none of the headers this view keeps');
  return pairTable(caption, ['Header', 'Value'], headers.map((h) => [h.name, h.value]));
}

/** A captioned table whose cells are strings or ready-made `td`s. */
function pairTable(caption, headings, rows) {
  const wrap = el('div');
  wrap.appendChild(el('h4', null, caption));
  const table = el('table', 'ctx-table pairs');
  const head = el('tr');
  for (const h of headings) head.appendChild(el('th', null, h));
  table.appendChild(el('thead')).appendChild(head);
  const body = table.appendChild(el('tbody'));
  for (const cells of rows) {
    const tr = el('tr');
    for (const cell of cells) tr.appendChild(cell instanceof Node ? cell : el('td', null, cell));
    body.appendChild(tr);
  }
  wrap.appendChild(table);
  return wrap;
}

function captionNote(caption, text) {
  const wrap = el('div');
  wrap.appendChild(el('h4', null, caption));
  wrap.appendChild(el('p', 'note', text));
  return wrap;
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

  const fields = resetDetailModal(entry.incoming ? 'Incoming transfer' : 'Outgoing transfer', false);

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
      const res = await api(`api/sop-class?uid=${encodeURIComponent(entry.sop_class_uid)}`);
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

// ── Log files ───────────────────────────────────────────────────────────────
//
// The files on disk, a page at a time. The server reads at most a bounded
// slice per request and says which byte range it covered; the pane keeps a
// window of at most MAX_FILE_RECORDS records and drops from the far end as it
// pages, remembering the offset it dropped from so paging back re-reads it.

const MAX_FILE_RECORDS = 3000;
const FILE_PAGE = 500;

const logFile = {
  files: [],
  name: null,
  current: false,
  // Byte range the pane covers, and the file's size when last read.
  start: 0,
  end: 0,
  size: 0,
  // Bumped per request, so a slow answer for a file no longer shown is dropped.
  req: 0,
};

async function loadLogFiles() {
  const note = document.getElementById('logfile-note');
  let listing;
  try {
    const res = await api('api/log-files');
    if (!res) return;
    if (!res.ok) {
      note.textContent = `unavailable (${res.status})`;
      return;
    }
    listing = await res.json();
  } catch (_) {
    note.textContent = 'unavailable';
    return;
  }

  logFile.files = listing.files;
  document.getElementById('logfile-count').textContent = listing.files.length;

  if (!listing.files.length) {
    note.textContent = listing.writing
      ? `No log files yet in ${listing.dir}.`
      : 'This instance does not write log files — set file = true under [log] in the configuration.';
  } else {
    note.textContent = listing.writing
      ? `In ${listing.dir}. Pages are read from disk on demand; use Download for the whole file.`
      : `In ${listing.dir}. This instance no longer writes log files; these are from earlier runs.`;
  }

  const select = document.getElementById('logfile-select');
  clear(select);
  for (const f of listing.files) {
    const when = f.modified_unix_ms ? fmtDateTime(f.modified_unix_ms) : '';
    const label = `${f.name} · ${fmtBytes(f.size)}${f.current ? ' · current' : ` · ${when}`}`;
    const opt = el('option', null, label);
    opt.value = f.name;
    select.appendChild(opt);
  }

  const known = listing.files.some((f) => f.name === logFile.name);
  if (known) {
    select.value = logFile.name;
  } else if (listing.files.length) {
    openLogFile(listing.files[0].name);
  } else {
    showLogFile(false);
  }
}

function showLogFile(visible) {
  document.getElementById('logfile-nav').hidden = !visible;
  document.getElementById('logfile').hidden = !visible;
  document.getElementById('logfile-download').hidden = !visible;
}

async function fetchLogPage(params) {
  const query = new URLSearchParams(params);
  query.set('level', document.getElementById('logfile-level').value);
  query.set('limit', String(FILE_PAGE));
  const q = document.getElementById('logfile-q').value.trim();
  if (q) query.set('q', q);

  const req = ++logFile.req;
  const status = document.getElementById('logfile-status');
  status.textContent = 'loading…';
  try {
    const res = await api(`api/log-files/${encodeURIComponent(logFile.name)}?${query}`);
    if (!res || req !== logFile.req) return null;
    if (!res.ok) {
      const body = await res.json().catch(() => ({}));
      status.textContent = body.error || `unavailable (${res.status})`;
      return null;
    }
    const page = await res.json();
    return req === logFile.req ? page : null;
  } catch (_) {
    if (req === logFile.req) status.textContent = 'unavailable';
    return null;
  }
}

function fileRecord(record) {
  const node = el('div', `log-line ${record.level || ''}`);
  node.dataset.offset = record.offset;
  // `2026-09-30T10:00:00.123456+02:00  INFO ThreadId(03) target: message`:
  // split so the level is coloured like the live log's, with the date kept —
  // an old file spans days.
  const m = record.level && /^(\S+)\s+(\S+)\s+([\s\S]*)$/.exec(record.text);
  if (m) {
    node.appendChild(el('span', 'ts', `${m[1].slice(0, 10)} ${m[1].slice(11, 23)}`));
    node.appendChild(el('span', 'lvl', m[2]));
    node.appendChild(el('span', 'msg', m[3]));
  } else {
    node.appendChild(el('span', 'msg', record.text));
  }
  return node;
}

function recordsFragment(records) {
  const frag = document.createDocumentFragment();
  for (const r of records) frag.appendChild(fileRecord(r));
  return frag;
}

/** Open `name` (or re-open the current file) at its end, or at its start. */
async function openLogFile(name, fromStart = false) {
  if (name) logFile.name = name;
  if (!logFile.name) return;
  const info = logFile.files.find((f) => f.name === logFile.name);
  logFile.current = Boolean(info && info.current);

  showLogFile(true);
  const download = document.getElementById('logfile-download');
  download.href = `api/log-files/${encodeURIComponent(logFile.name)}/download`;

  const page = await fetchLogPage(fromStart ? { after: 0 } : {});
  if (!page) return;

  const pane = document.getElementById('logfile');
  clear(pane);
  pane.appendChild(recordsFragment(page.records));
  Object.assign(logFile, { start: page.start, end: page.end, size: page.size });
  pane.scrollTop = fromStart ? 0 : pane.scrollHeight;
  renderLogFileStatus(page.records.length);
}

async function loadOlderLogRecords() {
  if (logFile.start <= 0) return;
  const page = await fetchLogPage({ before: logFile.start });
  if (!page) return;

  const pane = document.getElementById('logfile');
  const height = pane.scrollHeight;
  pane.insertBefore(recordsFragment(page.records), pane.firstChild);
  // Keep what the reader was looking at in place.
  pane.scrollTop += pane.scrollHeight - height;
  logFile.start = page.start;
  logFile.size = page.size;

  let dropped = null;
  while (pane.childElementCount > MAX_FILE_RECORDS) {
    dropped = pane.lastChild;
    pane.removeChild(dropped);
  }
  if (dropped) logFile.end = Number(dropped.dataset.offset);
  renderLogFileStatus(page.records.length);
}

async function loadNewerLogRecords() {
  const page = await fetchLogPage({ after: logFile.end });
  if (!page) return;

  const pane = document.getElementById('logfile');
  pane.appendChild(recordsFragment(page.records));
  logFile.end = page.end;
  logFile.size = page.size;

  let trimmed = false;
  while (pane.childElementCount > MAX_FILE_RECORDS) {
    const height = pane.scrollHeight;
    pane.removeChild(pane.firstChild);
    pane.scrollTop -= height - pane.scrollHeight;
    trimmed = true;
  }
  if (trimmed) logFile.start = Number(pane.firstChild.dataset.offset);
  renderLogFileStatus(page.records.length);
}

function renderLogFileStatus(lastPage) {
  const pane = document.getElementById('logfile');
  const shown = pane.childElementCount;
  const bytes = (n) => (n ? fmtBytes(n) : '0 B');
  let text = `${shown} records · ${bytes(logFile.start)}–${bytes(logFile.end)} of ${bytes(logFile.size)}`;
  // A filter that matched nothing in the slice read: the page still moved.
  if (!lastPage) text += ' · no matches in the last slice read, page on to keep searching';
  document.getElementById('logfile-status').textContent = text;

  const atStart = logFile.start <= 0;
  // The current file keeps growing, so there may be something newer to read.
  const atEnd = logFile.end >= logFile.size && !logFile.current;
  document.getElementById('logfile-first').disabled = atStart;
  document.getElementById('logfile-older').disabled = atStart;
  document.getElementById('logfile-newer').disabled = atEnd;
}

// ── FHIR subscriptions ──────────────────────────────────────────────────────

async function loadSubscriptions() {
  if (!state.hello || !state.hello.cfg.archive) return;

  const table = document.getElementById('subs-table');
  let items;
  try {
    const res = await api('api/subscriptions');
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
    const res = await api(`api/subscriptions/${encodeURIComponent(id)}`, { method: 'DELETE' });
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

// ── Performance ─────────────────────────────────────────────────────────────
//
// Timings come from /api/perf, polled only while the tab is open. The gateway
// keeps them whether or not anyone is watching, so opening the tab late loses
// nothing, and a page left on another tab costs the gateway nothing extra.

const PERF_POLL_MS = 2000;
const MAX_PERF_ASSOCS = 500;
// Rows drawn into the table; the chart plots everything held.
const PERF_OP_ROWS = 200;
// The operations table, until "show all": the newest that did not complete and
// the most unusually slow completed ones, this many of each.
const PERF_OUTLIERS = 10;
const SVG_NS = 'http://www.w3.org/2000/svg';

// Clients on one chart get a colour of their own from these many slots: the
// categorical colours that stay apart pairwise in a scatter plot, also under
// colour-vision deficiency. Further selected clients share a neutral one.
const CLIENT_SLOTS = 3;
// A plot with more dots than half its width in pixels turns into a band per
// interval, with only the slow and the failed operations as dots.
const DENSE_DOTS_PER_PX = 0.5;
// Width of one interval of the band, and the operations it needs for one.
const BAND_PX = 14;
const BAND_MIN_OPS = 5;
const PANEL_MIN_WIDTH = 320;

const CLIENT_ROLES = {
  ae: ['AE title', 'A DIMSE requester, by its calling AE title'],
  ip: ['address', 'An HTTP requester, by its IP address'],
  destination: ['SEND-RS', 'A SEND-RS destination the gateway sent to'],
};

// Fixed order: a protocol keeps its colour whatever the filter shows.
const PROTOCOLS = [
  { id: 'dimse', label: 'DIMSE' },
  { id: 'dicomweb', label: 'DICOMweb' },
  { id: 'fhir', label: 'FHIR' },
];

const OUTCOME_LABELS = {
  success: 'success',
  warning: 'warning',
  failure: 'failed',
  aborted: 'aborted',
  released: 'released',
  peer_aborted: 'aborted by peer',
  idle_timeout: 'idle timeout',
  refused: 'refused',
  limit_reached: 'refused: association limit',
  negotiation_failed: 'negotiation failed',
  peer_busy: 'rejected: peer busy',
};

// Operation kinds the viewer has hidden. Stored as the hidden set rather than
// the shown one, so a kind that appears later is visible until hidden.
const PERF_HIDDEN_KEY = 'dicom-gateway.perf-hidden-kinds';

function loadHiddenKinds() {
  try {
    const stored = JSON.parse(localStorage.getItem(PERF_HIDDEN_KEY) || '[]');
    return new Set(Array.isArray(stored) ? stored : []);
  } catch (_) {
    return new Set();
  }
}

function saveHiddenKinds() {
  try {
    localStorage.setItem(PERF_HIDDEN_KEY, JSON.stringify([...perf.hiddenKinds]));
  } catch (_) {
    // Storage blocked: the filter simply does not survive a reload.
  }
}

// Clients the viewer has selected, in the order selected, with the colour
// slot each was given — kept with the client, so selecting or dropping
// another never repaints it.
const PERF_CLIENTS_KEY = 'dicom-gateway.perf-clients';
const PERF_CHART_MODE_KEY = 'dicom-gateway.perf-chart-mode';

function loadClientSelection() {
  const selection = { selected: [], slots: new Map() };
  try {
    const stored = JSON.parse(localStorage.getItem(PERF_CLIENTS_KEY) || '{}');
    if (!Array.isArray(stored.selected)) return selection;
    selection.selected = stored.selected.filter((id) => typeof id === 'string');
    for (const id of selection.selected) {
      const slot = stored.slots ? stored.slots[id] : undefined;
      if (Number.isInteger(slot) && slot >= 0 && slot < CLIENT_SLOTS
        && ![...selection.slots.values()].includes(slot)) {
        selection.slots.set(id, slot);
      }
    }
  } catch (_) {
    // Nothing stored, or storage blocked: nothing selected.
  }
  return selection;
}

function saveClientSelection() {
  try {
    localStorage.setItem(PERF_CLIENTS_KEY, JSON.stringify({
      selected: perf.selected,
      slots: Object.fromEntries(perf.clientSlots),
    }));
  } catch (_) {
    // Storage blocked: the selection simply does not survive a reload.
  }
}

// The operation summary's phase columns, and which collapsible sections are open.
const PERF_PHASES_KEY = 'dicom-gateway.perf-summary-phases';
const PERF_SECTIONS_KEY = 'dicom-gateway.perf-open-sections';

function loadStoredJson(key, fallback) {
  try {
    const value = JSON.parse(localStorage.getItem(key));
    return value === null ? fallback : value;
  } catch (_) {
    return fallback;
  }
}

function storeJson(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch (_) {
    // Storage blocked: the choice simply does not survive a reload.
  }
}

function setSummaryPhases(on) {
  document.getElementById('perf-summary-phases').checked = on;
  document.getElementById('perf-summary').classList.toggle('show-phases', on);
}

/** Restores the open sections, and remembers them as they are toggled. */
function initPerfSections() {
  const stored = loadStoredJson(PERF_SECTIONS_KEY, []);
  const open = new Set(Array.isArray(stored) ? stored : []);
  for (const section of document.querySelectorAll('details.perf-section')) {
    section.open = open.has(section.dataset.section);
    section.addEventListener('toggle', () => {
      if (section.open) open.add(section.dataset.section);
      else open.delete(section.dataset.section);
      storeJson(PERF_SECTIONS_KEY, [...open]);
    });
  }
}

function loadChartMode() {
  try {
    return localStorage.getItem(PERF_CHART_MODE_KEY) === 'clients' ? 'clients' : 'combined';
  } catch (_) {
    return 'combined';
  }
}

const storedClients = loadClientSelection();

const perf = {
  hiddenKinds: loadHiddenKinds(),
  // Client ids; none selected means every client.
  selected: storedClients.selected,
  clientSlots: storedClients.slots,
  // The latest report's clients, by id.
  clientById: new Map(),
  // `combined`: one chart; `clients`: one small chart per client.
  chartMode: loadChartMode(),
  // Another fetch was asked for while one was running.
  again: false,
  // Per plotted <svg>: its dots, for hover and click.
  chartPoints: new Map(),
  // Kinds the filter menu was last built from, so it is rebuilt only when a
  // new kind appears and never under the pointer of someone using it.
  menuSignature: null,
  // Generation and start time of the rows held, so a reset or a restart —
  // both of which start the sequence numbers over — is noticed.
  key: null,
  opSeq: 0,
  assocSeq: 0,
  ops: [],
  assocs: [],
  report: null,
  timer: null,
  loading: false,
  active: null,
  // The operation whose backend requests the detail dialog is fetching.
  detailSeq: null,
  // The operations table lists every held operation, not only the outliers.
  showAllOps: false,
  // The gateway's wall clock minus this browser's, at the last report: the
  // live feed's ages and the recorder's timestamps meet on the gateway's.
  clockOffset: 0,
};

function protocolLabel(id) {
  const entry = PROTOCOLS.find((p) => p.id === id);
  return entry ? entry.label : id;
}

function outcomeLabel(outcome) {
  return OUTCOME_LABELS[outcome] || outcome;
}

function isCompleted(op) {
  return op.outcome === 'success' || op.outcome === 'warning';
}

function sameDay(a, b) {
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

/** `09-30`: month and day. */
function fmtDay(unixMs) {
  const d = new Date(unixMs);
  return `${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
}

/** `14:05:09.123`, with the day in front when it is not today. */
function fmtStamp(unixMs) {
  return sameDay(new Date(unixMs), new Date()) ? fmtTime(unixMs) : `${fmtDay(unixMs)} ${fmtTime(unixMs)}`;
}

/** A time-axis label: `14:05:09`, or `09-29 14:05` on an axis that spans days. */
function fmtAxisTime(ms, domain) {
  return sameDay(new Date(domain.start), new Date(domain.end))
    ? fmtTime(ms).slice(0, 8)
    : `${fmtDay(ms)} ${fmtTime(ms).slice(0, 5)}`;
}

function clientLabel(id) {
  const client = perf.clientById.get(id);
  return client ? client.label : id.slice(id.indexOf(':') + 1);
}

/** The colour class of a client on the one chart. */
function clientClass(id) {
  const slot = perf.clientSlots.get(id);
  return slot === undefined ? 'client-other' : `client-${slot}`;
}

/** Microseconds, in whichever unit keeps the number short. */
function fmtUs(us) {
  if (us === null || us === undefined) return '—';
  if (us < 1000) return `${us} µs`;
  if (us < 10000) return `${(us / 1000).toFixed(2)} ms`;
  if (us < 1e6) return `${(us / 1000).toFixed(us < 100000 ? 1 : 0)} ms`;
  if (us < 60e6) return `${(us / 1e6).toFixed(2)} s`;
  return fmtDuration(us / 1e6);
}

/** A decade on the chart's axis: 100 µs, 1 ms, 10 s. */
function fmtDecade(us) {
  if (us < 1000) return `${us} µs`;
  if (us < 1e6) return `${us / 1000} ms`;
  return `${us / 1e6} s`;
}

function fmtBytes(n) {
  if (!n) return '—';
  const units = ['B', 'kB', 'MB', 'GB', 'TB'];
  let value = n;
  let i = 0;
  while (value >= 1000 && i < units.length - 1) {
    value /= 1000;
    i += 1;
  }
  return `${value.toFixed(i && value < 10 ? 1 : 0)} ${units[i]}`;
}

/** `amount / unit` per second of operation time. */
function fmtRate(amount, busyUs, unit) {
  if (!amount || !busyUs) return '—';
  const rate = amount / unit / (busyUs / 1e6);
  if (rate >= 100) return rate.toFixed(0);
  return rate.toFixed(rate >= 10 ? 1 : 2);
}

function statusText(op) {
  if (op.status === null || op.status === undefined) return null;
  return op.protocol === 'dimse'
    ? `0x${op.status.toString(16).toUpperCase().padStart(4, '0')}`
    : String(op.status);
}

function numCell(text) {
  return el('td', 'num', text);
}

// The DICOMweb backend's phases, in the order a request meets them: field,
// short name for the table split, name in the breakdown, and what a large one
// means.
const DICOMWEB_PHASES = [
  ['pool_us', 'wait', 'connection wait',
    'Parallel downloads waiting for a connection from the retrieve pool. A download keeps its connection until its '
    + 'instance is handed on, so with a large delivery time this is the requester being slower than the downloads; '
    + 'otherwise max_parallel_connections is too low, or other retrieves hold the pool'],
  ['upload_us', 'upload', 'upload', 'Sending STOW-RS bodies: bandwidth to the backend'],
  ['server_us', 'server', 'server',
    'Request sent, waiting for the response headers: backend processing and network round trip, including setting up a new connection'],
  ['download_us', 'download', 'download', 'Waiting for response body bytes: bandwidth from the backend'],
  ['decode_us', 'decode', 'decode', 'Parsing QIDO-RS JSON answers'],
  ['retry_us', 'retry', 'retry pause', 'Backing off after the backend answered 503 or 429: it is shedding load'],
  ['resume_us', 'resume', 'resume',
    'A result was ready; waiting for the request to be scheduled again to pick it up: the gateway is busy'],
];

const DICOMWEB_TITLE = 'DICOMweb backend, wall time with at least one request in each phase '
  + '(parallel requests overlap, so the parts can add up to more than the backend time):\n'
  + DICOMWEB_PHASES.map(([, , name, hint]) => `${name}: ${hint}`).join('\n');

// The DIMSE backend's phases, in the order an operation meets them: field,
// short name for the table split, name in the breakdown, and what a large one
// means.
const DIMSE_PHASES = [
  ['permit_us', 'permit', 'permit wait',
    'Waiting for one of the backend\'s outbound-association slots: max_connections is too low, or other '
    + 'operations hold them — a retrieve holds its slot for the whole transfer'],
  ['associate_us', 'associate', 'associate',
    'Connecting and negotiating the association, including the pauses before retrying a transient '
    + 'A-ASSOCIATE-RJ. Nothing is pooled, so every operation pays it once'],
  ['wait_us', 'wait', 'wait',
    'Request sent, waiting for the PACS\'s first response: query planning, or the first instance being '
    + 'fetched from its storage'],
  ['stream_us', 'stream', 'stream',
    'Awaiting further PDUs of a transfer: bandwidth from the PACS. The wait for the requester to take an '
    + 'instance is delivery, not this'],
  ['send_us', 'send', 'send',
    'C-STORE datasets going out, each until its C-STORE-RSP: bandwidth to the PACS'],
  ['resume_us', 'resume', 'resume',
    'A result was ready; waiting for the request to be scheduled again to pick it up: the gateway is busy'],
];

const DIMSE_TITLE = 'DIMSE backend, wall time with at least one association in each phase '
  + '(parallel associations overlap, so the parts can add up to more than the backend time):\n'
  + DIMSE_PHASES.map(([, , name, hint]) => `${name}: ${hint}`).join('\n');

/**
 * Backend time, with a split beneath: the archive's database / file /
 * thread-wait / resume, or the non-zero phases of the DICOMweb or DIMSE
 * backend.
 */
function backendCell(us, archive, dicomweb, dimse) {
  const td = numCell(fmtUs(us));
  if (archive) {
    td.appendChild(el('span', 'phase-split',
      `db ${fmtUs(archive.db_us)} · file ${fmtUs(archive.file_us)} · wait ${fmtUs(archive.queue_us)}` +
      ` · resume ${fmtUs(archive.resume_us)}`));
    td.title = 'Archive: database · file I/O · waiting for a worker thread · '
      + 'result ready, waiting for the request to resume';
  } else if (dicomweb) {
    td.appendChild(phaseSplit(DICOMWEB_PHASES, dicomweb));
    td.title = DICOMWEB_TITLE;
  } else if (dimse) {
    td.appendChild(phaseSplit(DIMSE_PHASES, dimse));
    td.title = DIMSE_TITLE;
  }
  return td;
}

/** `associate 30 ms · wait 120 ms · stream 2.4 s`, leaving out the zeroes. */
function phaseSplit(phases, values) {
  const parts = phases
    .filter(([key]) => values[key] > 0)
    .map(([key, short]) => `${short} ${fmtUs(values[key])}`);
  return el('span', 'phase-split', parts.join(' · '));
}

function outcomeCell(outcome) {
  return el('td', `outcome ${outcome}`, outcomeLabel(outcome));
}

function setPerfPolling(on) {
  clearInterval(perf.timer);
  perf.timer = null;
  if (!on) {
    hidePerfTooltip();
    return;
  }
  loadPerf();
  perf.timer = setInterval(loadPerf, PERF_POLL_MS);
}

/**
 * Fetch what is new. `again`: when a fetch is already running, fetch once
 * more after it — its answer was asked for before the change that calls.
 */
async function loadPerf(again = false) {
  if (document.hidden) return;
  if (perf.loading) {
    perf.again = perf.again || again;
    return;
  }
  perf.loading = true;
  try {
    do {
      perf.again = false;
      await fetchPerf();
    } while (perf.again);
  } finally {
    perf.loading = false;
  }
}

async function fetchPerf() {
  const params = new URLSearchParams({
    since_op_seq: perf.opSeq,
    since_assoc_seq: perf.assocSeq,
    generation: perf.report ? perf.report.generation : 0,
  });
  // The operation summary is merged over these on the gateway.
  if (perf.selected.length) params.set('clients', perf.selected.join('\\'));

  let report;
  try {
    const res = await api(`api/perf?${params}`);
    if (!res || !res.ok) return;
    report = await res.json();
  } catch (_) {
    return; // the live feed already shows that the gateway is unreachable
  }

  // A reset or a restart starts the sequence numbers over. Rows from before
  // would mix two runs and the cursors just sent meant nothing, so start again.
  const key = `${report.generation}:${report.since_unix_ms}`;
  if (perf.key !== key) {
    const heldRows = perf.opSeq > 0 || perf.assocSeq > 0;
    perf.key = key;
    perf.ops = [];
    perf.assocs = [];
    perf.opSeq = 0;
    perf.assocSeq = 0;
    if (heldRows) {
      await fetchPerf();
      return;
    }
  }

  for (const op of report.ops) perf.ops.push(op);
  keepHeldOps(report);
  for (const assoc of report.assocs) perf.assocs.push(assoc);
  if (perf.assocs.length > MAX_PERF_ASSOCS) perf.assocs.splice(0, perf.assocs.length - MAX_PERF_ASSOCS);

  perf.opSeq = report.op_seq;
  perf.assocSeq = report.assoc_seq;
  perf.report = report;
  perf.clockOffset = report.now_unix_ms - Date.now();
  perf.clientById = new Map(report.clients.map((c) => [c.id, c]));
  renderPerfViews();
}

/** Both tabs poll /api/perf: render whichever of them is showing. */
function renderPerfViews() {
  if (panelShown('Performance')) renderPerf();
  if (panelShown('Associations')) renderAssocs();
}

/**
 * Hold what the gateway holds: each client's newest operations, and nothing
 * of a client it has forgotten.
 */
function keepHeldOps(report) {
  const held = new Set(report.clients.map((c) => c.id));
  const kept = [];
  const counts = new Map();
  for (let i = perf.ops.length - 1; i >= 0; i -= 1) {
    const op = perf.ops[i];
    const n = counts.get(op.client) || 0;
    if (!held.has(op.client) || n >= report.ops_per_client) continue;
    counts.set(op.client, n + 1);
    kept.push(op);
  }
  perf.ops = kept.reverse();
}

function renderPerf() {
  const report = perf.report;
  if (!report) return;

  const windowKey = document.getElementById('perf-window').value;
  const protocol = document.getElementById('perf-protocol').value;
  const shown = (id) => protocol === 'all' || id === protocol;
  const kindShown = (item) => shown(item.protocol) && !perf.hiddenKinds.has(item.kind);
  const selected = new Set(perf.selected);
  const clientShown = (op) => !selected.size || selected.has(op.client);

  // One status line: the summaries' window, then the retrieve cache.
  const status = document.getElementById('perf-since');
  const cache = retrieveCacheStatus(report.retrieve_cache);
  status.textContent = (windowKey === 'recent'
    ? `Summaries cover the last ${Math.round(report.window_secs / 60)} minutes`
    : `Summaries cover everything since ${new Date(report.since_unix_ms).toLocaleString()}`)
    + (cache ? ` · ${cache.text}` : '') + '.';
  status.title = cache ? cache.title : '';

  renderOpFilterMenu(report.kinds);
  renderClients(report, windowKey, shown);
  // Merged over the selected clients by the gateway.
  renderPerfSummary(report.op_summary.filter(kindShown), windowKey);
  // Associations are not filtered by operation: hiding C-ECHO does not make
  // the associations that carried one any shorter.
  renderAssocSummary(report.assoc_summary[windowKey], report.out_assoc_summary[windowKey], shown('dimse'));
  document.getElementById('perf-assoc-note').hidden = !selected.size;
  renderRequestSummary(report.request_summary || [], windowKey);

  const ops = perf.ops.filter((op) => kindShown(op) && clientShown(op));
  renderPerfCharts(ops);
  renderPerfOps(ops);
}

// ── Performance: clients ────────────────────────────────────────────────────
//
// Who sent the operations: a DIMSE requester by its calling AE title, an HTTP
// requester by its IP address, a SEND-RS transaction by its destination. The
// gateway keeps each client's recent operations apart, so a busy one cannot
// push a quiet one's out. Selecting clients narrows the operation summary,
// the chart and the tables to them.

const CLIENT_ROLE_ORDER = ['ae', 'ip', 'destination'];

function compareClients(a, b) {
  return CLIENT_ROLE_ORDER.indexOf(a.role) - CLIENT_ROLE_ORDER.indexOf(b.role)
    || a.label.localeCompare(b.label, undefined, { numeric: true });
}

function opCount(stats) {
  return stats.ok + stats.warnings + stats.failed + stats.aborted;
}

function renderClients(report, windowKey, shown) {
  const table = document.getElementById('perf-clients');
  const selected = new Set(perf.selected);
  document.getElementById('perf-client-count').textContent = report.clients.length;
  document.getElementById('perf-clients-clear').hidden = !selected.size;

  const notes = [];
  if (selected.size) {
    const missing = perf.selected.filter((id) => !perf.clientById.has(id)).length;
    notes.push(`${selected.size} selected: the operation summary, the chart and the tables below cover only `
      + `${selected.size === 1 ? 'this client' : 'these clients'}.`);
    if (missing) notes.push(`${missing} of them sent nothing since the measurements started.`);
  } else {
    notes.push('None selected: everything below covers every client. Tick clients to narrow it down.');
  }
  notes.push(`Each client keeps its last ${report.ops_per_client} operations.`);
  if (report.clients_dropped) {
    notes.push(`${report.clients_dropped} idle ${report.clients_dropped === 1 ? 'client was' : 'clients were'} `
      + 'forgotten to make room for new ones.');
  }
  document.getElementById('perf-client-note').textContent = notes.join(' ');

  const clients = report.clients
    .filter((c) => selected.has(c.id) || c.protocols.some(shown))
    .sort(compareClients);
  if (!clients.length) {
    emptyRow(table, 10, report.clients.length ? 'no clients used this protocol' : 'no clients seen yet');
    return;
  }

  // The swatch matches the chart only while it colours by client.
  const swatches = perf.chartMode === 'combined' && selected.size > 1;
  const body = table.tBodies[0];
  clear(body);
  for (const c of clients) {
    const st = c[windowKey];
    const count = opCount(st);
    const tr = el('tr', selected.has(c.id) ? 'selected' : null);
    tr.dataset.client = c.id;

    const pick = el('td', 'col-pick');
    const box = el('input');
    box.type = 'checkbox';
    box.checked = selected.has(c.id);
    box.dataset.client = c.id;
    box.title = `Show only the selected clients' operations`;
    pick.appendChild(box);
    if (swatches && box.checked) pick.appendChild(el('span', `legend-dot ${clientClass(c.id)}`));

    const [role, roleTitle] = CLIENT_ROLES[c.role] || [c.role, ''];
    const roleCell = el('td', null, role);
    roleCell.title = roleTitle;
    const addrs = el('td', null, c.addrs.length ? c.addrs.join(', ') : '—');
    if (c.addrs.length) addrs.title = 'Addresses its associations came from, most recent last';
    const failed = st.failed + st.aborted;
    const ops = numCell(count || '—');
    ops.title = `${c.held} recent operation${c.held === 1 ? '' : 's'} held for the chart and the tables`;

    tr.append(
      pick,
      el('td', null, c.label),
      roleCell,
      el('td', null, c.protocols.map(protocolLabel).join(', ')),
      addrs,
      ops,
      el('td', failed ? 'num outcome failure' : 'num', failed || '—'),
      numCell(fmtUs(st.p50_us)),
      numCell(fmtUs(st.p95_us)),
      numCell(`${fmtDuration((report.now_unix_ms - c.last_unix_ms) / 1000)} ago`),
    );
    body.appendChild(tr);
  }
}

function setClientSelected(id, on) {
  const i = perf.selected.indexOf(id);
  if (on && i < 0) {
    perf.selected.push(id);
  } else if (!on && i >= 0) {
    perf.selected.splice(i, 1);
    perf.clientSlots.delete(id);
  }
  assignClientSlots();
  clientSelectionChanged();
}

/** Only this client, on the one chart: from a small chart's title. */
function selectOnlyClient(id) {
  perf.selected = [id];
  perf.clientSlots = new Map();
  assignClientSlots();
  setChartMode('combined');
  clientSelectionChanged();
}

function clearClientSelection() {
  perf.selected = [];
  perf.clientSlots = new Map();
  clientSelectionChanged();
}

/** Free colour slots go to the earliest selected clients without one. */
function assignClientSlots() {
  for (const id of perf.selected) {
    if (perf.clientSlots.has(id)) continue;
    const used = new Set(perf.clientSlots.values());
    const free = [...Array(CLIENT_SLOTS).keys()].find((slot) => !used.has(slot));
    if (free === undefined) break;
    perf.clientSlots.set(id, free);
  }
}

function clientSelectionChanged() {
  saveClientSelection();
  renderPerf();
  // The operation summary is merged on the gateway: ask for it again.
  loadPerf(true);
}

function setChartMode(mode) {
  perf.chartMode = mode;
  document.getElementById('perf-chart-mode').value = mode;
  try {
    localStorage.setItem(PERF_CHART_MODE_KEY, mode);
  } catch (_) {
    // Storage blocked: the mode simply does not survive a reload.
  }
}

function recordTitle(kind) {
  if (kind.excluded_in_config) {
    return kind.recorded
      ? 'Recording until the next restart; [performance] exclude in the configuration switches it off'
      : 'Not recorded: [performance] exclude in the configuration. Tick to record until the next restart';
  }
  return kind.recorded
    ? 'Recorded. Untick to stop recording until the next restart'
    : 'Not recorded until the next restart';
}

/**
 * The operations menu: per kind, whether this page shows it and whether the
 * gateway records it at all.
 *
 * "show" is this browser's view and costs nothing to change. "record" is the
 * gateway's, shared by everyone watching, and lasts until the next restart —
 * the configuration file's [performance] section decides the default.
 */
function renderOpFilterMenu(kinds) {
  const signature = kinds.map((k) => `${k.kind}:${k.recorded}:${k.excluded_in_config}`).join(',');
  if (signature !== perf.menuSignature) {
    perf.menuSignature = signature;
    const menu = document.getElementById('perf-op-filter-menu');
    clear(menu);

    const grid = el('div', 'op-filter-grid');
    grid.append(
      el('span', 'op-filter-head', 'Operation'),
      el('span', 'op-filter-head', 'show'),
      el('span', 'op-filter-head', 'record'),
    );

    // The kinds arrive grouped by protocol, in the summary table's order.
    let group = null;
    for (const kind of kinds) {
      if (kind.protocol !== group) {
        group = kind.protocol;
        grid.appendChild(el('span', 'op-filter-group', protocolLabel(group)));
      }

      const name = el('span', kind.recorded ? null : 'not-recorded', kind.label);
      if (kind.excluded_in_config) name.appendChild(el('span', 'op-filter-flag', 'off in config'));

      const show = el('input');
      show.type = 'checkbox';
      show.dataset.kind = kind.kind;
      show.dataset.role = 'show';
      show.checked = !perf.hiddenKinds.has(kind.kind);
      show.title = `Show ${kind.label} on this page`;

      const record = el('input');
      record.type = 'checkbox';
      record.dataset.kind = kind.kind;
      record.dataset.role = 'record';
      record.checked = kind.recorded;
      record.title = recordTitle(kind);

      grid.append(name, show, record);
    }
    menu.appendChild(grid);

    const actions = el('div', 'op-filter-actions');
    for (const action of ['all', 'none']) {
      const button = el('button', null, `show ${action}`);
      button.type = 'button';
      button.dataset.action = action;
      actions.appendChild(button);
    }
    menu.appendChild(actions);
    menu.appendChild(el('p', 'op-filter-note',
      'Recording changes apply to everyone and last until the next restart.'));
  }

  const hidden = kinds.filter((k) => perf.hiddenKinds.has(k.kind)).length;
  const unrecorded = kinds.filter((k) => !k.recorded).length;
  const parts = [];
  if (hidden) parts.push(`${hidden} hidden`);
  if (unrecorded) parts.push(`${unrecorded} not recorded`);
  document.getElementById('perf-op-filter-label').textContent =
    `operations: ${parts.length ? parts.join(' · ') : 'all'}`;
}

function setKindsHidden(kinds, hidden) {
  for (const kind of kinds) {
    if (hidden) perf.hiddenKinds.add(kind);
    else perf.hiddenKinds.delete(kind);
  }
  saveHiddenKinds();
  for (const box of document.querySelectorAll('#perf-op-filter-menu input[data-role=show]')) {
    box.checked = !perf.hiddenKinds.has(box.dataset.kind);
  }
  renderPerf();
}

async function setKindRecorded(box) {
  const recorded = box.checked;
  box.disabled = true;
  try {
    const res = await api('api/perf/recording', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ kind: box.dataset.kind, recorded }),
    });
    if (!res) return;
    if (!res.ok) {
      const body = await res.json().catch(() => ({}));
      window.alert(body.error || `Change failed (${res.status})`);
      box.checked = !recorded;
      return;
    }
  } catch (e) {
    window.alert(`Change failed: ${e}`);
    box.checked = !recorded;
    return;
  } finally {
    box.disabled = false;
  }
  loadPerf();
}

function renderPerfSummary(rows, windowKey) {
  const table = document.getElementById('perf-summary');
  const live = rows.filter((s) => {
    const st = s[windowKey];
    return st.ok + st.warnings + st.failed + st.aborted > 0;
  });

  if (!live.length) {
    let text = windowKey === 'recent' ? 'no operations in the last 5 minutes' : 'no operations measured yet';
    if (perf.selected.length) text += ' from the selected clients';
    if (perf.hiddenKinds.size) text += ' among the operations shown';
    emptyRow(table, 18, text);
    return;
  }

  // Hidden until "phases" is ticked; the header cells carry the same class.
  const phase = (td) => {
    td.classList.add('col-phase');
    return td;
  };
  const body = table.tBodies[0];
  clear(body);
  for (const s of live) {
    const st = s[windowKey];
    const tr = el('tr');
    tr.append(
      el('td', null, s.label),
      el('td', null, s.via),
      numCell(st.ok),
      numCell(st.warnings || '—'),
      numCell(st.failed || '—'),
      numCell(st.aborted || '—'),
      numCell(fmtUs(st.p50_us)),
      numCell(fmtUs(st.p95_us)),
      phase(numCell(fmtUs(st.p99_us))),
      numCell(fmtUs(st.max_us)),
      phase(numCell(st.mean_receive_us ? fmtUs(st.mean_receive_us) : '—')),
      phase(backendCell(st.mean_backend_us, st.mean_db_us === null ? null : {
        db_us: st.mean_db_us,
        file_us: st.mean_file_us,
        queue_us: st.mean_queue_us,
        resume_us: st.mean_resume_us,
      }, st.dicomweb, st.dimse)),
      phase(numCell(st.mean_script_us == null ? '—' : fmtUs(st.mean_script_us))),
      phase(numCell(fmtUs(st.mean_gateway_us))),
      phase(numCell(fmtUs(st.mean_delivery_us))),
      phase(numCell(fmtUs(st.mean_first_us))),
      numCell(fmtRate(st.instances, st.busy_us, 1)),
      phase(numCell(fmtRate(st.bytes, st.busy_us, 1e6))),
    );
    body.appendChild(tr);
  }
}

/**
 * One row per direction: associations peers opened, and the C-STORE
 * associations the gateway opened to move destinations. Kept apart because
 * the gateway's own associations say nothing about how its peers use it.
 */
function renderAssocSummary(inbound, outbound, dimseShown) {
  const table = document.getElementById('perf-assoc-summary');
  const hint = document.getElementById('perf-assoc-hint');
  hint.textContent = '';
  hint.classList.remove('failure');
  if (!dimseShown) {
    emptyRow(table, 12, 'associations are DIMSE only');
    return;
  }
  const count = (s) => s.released + s.idle_timeout + s.aborted + s.failed;
  const rows = [['in', inbound], ['out', outbound]].filter(([, stats]) => count(stats) > 0);
  // What the closed section would show at a glance.
  const failed = inbound.failed + outbound.failed;
  hint.textContent = rows.map(([direction, stats]) => `${count(stats)} ${direction}`)
    .concat(failed ? [`${failed} failed`] : []).join(' · ');
  hint.classList.toggle('failure', failed > 0);
  if (!rows.length) {
    emptyRow(table, 12, 'no associations in this window');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const [direction, stats] of rows) {
    const tr = el('tr');
    tr.append(
      directionCell(direction),
      numCell(stats.released),
      numCell(stats.idle_timeout || '—'),
      numCell(stats.aborted || '—'),
      numCell(stats.failed || '—'),
      numCell(fmtUs(stats.p50_us)),
      numCell(fmtUs(stats.p95_us)),
      numCell(fmtUs(stats.max_us)),
      numCell(fmtUs(stats.mean_setup_us)),
      numCell(stats.mean_ops === null ? '—' : stats.mean_ops.toFixed(1)),
      numCell(stats.instances || '—'),
      numCell(fmtBytes(stats.bytes)),
    );
    body.appendChild(tr);
  }
}

/**
 * The backend's WADO-RS retrieve cache (DIMSE, or binary DICOMweb), for the
 * status line: its hit rate up front, the rest on hover. Null without one.
 */
function retrieveCacheStatus(cache) {
  if (!cache) return null;
  const asked = cache.hits + cache.misses;
  const text = asked
    ? `retrieve cache ${Math.round((100 * cache.hits) / asked)}% hits`
    : 'retrieve cache unused';
  const title = `Retrieve cache: ${cache.instances} instance${cache.instances === 1 ? '' : 's'}, `
    + `${fmtBytes(cache.bytes)} of ${fmtBytes(cache.max_bytes)}; `
    + `${cache.hits} hit${cache.hits === 1 ? '' : 's'}, ${cache.misses} miss${cache.misses === 1 ? '' : 'es'}`
    + ' since start.';
  return { text, title };
}

/**
 * The DICOMweb backend's requests by kind. Shown once any were recorded; the
 * protocol and operation filters do not apply — it is the backend's view.
 */
function renderRequestSummary(summary, windowKey) {
  document.getElementById('perf-requests').hidden = !summary.length;
  if (!summary.length) return;
  const table = document.getElementById('perf-request-summary');
  const rows = summary.filter((s) => s[windowKey].count > 0);
  const total = rows.reduce((n, s) => n + s[windowKey].count, 0);
  const failed = rows.reduce((n, s) => n + s[windowKey].failed, 0);
  const hint = document.getElementById('perf-request-hint');
  hint.textContent = total ? `${total} request${total === 1 ? '' : 's'}${failed ? ` · ${failed} failed` : ''}` : '';
  hint.classList.toggle('failure', failed > 0);
  if (!rows.length) {
    emptyRow(table, 12, windowKey === 'recent' ? 'no requests in the last 5 minutes' : 'no requests measured yet');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const s of rows) {
    const st = s[windowKey];
    const tr = el('tr');
    tr.append(
      el('td', null, s.label),
      numCell(st.count),
      numCell(st.failed || '—'),
      numCell(st.aborted || '—'),
      numCell(st.retried || '—'),
      numCell(fmtUs(st.p50_headers_us)),
      numCell(fmtUs(st.p95_headers_us)),
      numCell(fmtUs(st.p50_us)),
      numCell(fmtUs(st.p95_us)),
      numCell(fmtUs(st.max_us)),
      numCell(fmtRate(st.bytes_in, st.download_us, 1e6)),
      numCell(fmtBytes(st.bytes_out)),
    );
    body.appendChild(tr);
  }
}

// What an outbound association was for, as the column shows it.
const ASSOC_PURPOSE = {
  backend: ['backend', 'opened by the DIMSE backend to serve an operation'],
  destination: ['destination', 'opened by the gateway to a move or SEND-RS destination'],
};

/**
 * Inbound: a peer opened it. Outbound: the gateway opened it, either to reach
 * its backend or to deliver to a destination — told apart by `purpose`.
 */
function directionCell(direction, purpose) {
  const outbound = direction === 'out';
  const td = el('td', `col-dir ${outbound ? 'outgoing' : 'incoming'}`, outbound ? '↑ out' : '↓ in');
  td.title = outbound ? 'opened by the gateway' : 'opened by the peer';
  const named = outbound && ASSOC_PURPOSE[purpose];
  if (named) {
    td.appendChild(el('span', 'assoc-purpose', named[0]));
    td.title = named[1];
  }
  return td;
}

// ── Performance: unusually slow operations ──────────────────────────────────
//
// Absolute time says little: a 50 MB dose takes longer than a 500 kB image
// however well both go. An operation is judged against comparable ones
// instead — same kind, same backend, a payload of about the same size — by
// how many times their median it took. Payload sizes are grouped in half
// decades (1–3 MB, 3–10 MB, …); operations without one (C-FIND, QIDO-RS,
// C-ECHO) form one group per kind and backend. Groups come from every held
// operation, whichever clients are selected, so a slow client stands out.

/** Operations a group needs before any of them is judged. */
const OUTLIER_MIN_PEERS = 5;
/** How many times the group's median an operation must take to be listed. */
const OUTLIER_RATIO = 2;

function sizeBucket(bytes) {
  return bytes > 0 ? Math.floor(2 * Math.log10(bytes)) : null;
}

/** `1.0 MB–3.2 MB`, or null for the group without a payload. */
function bucketRange(bucket) {
  if (bucket === null) return null;
  return `${fmtBytes(10 ** (bucket / 2))}–${fmtBytes(10 ** ((bucket + 1) / 2))}`;
}

function peerKey(op) {
  return `${op.kind}|${op.via}|${sizeBucket(op.bytes)}`;
}

/** Per group: the sorted total times of its completed operations. */
function peerGroups(ops) {
  const groups = new Map();
  for (const op of ops) {
    if (!isCompleted(op) || op.total_us === null || op.total_us === undefined) continue;
    const key = peerKey(op);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(op.total_us);
  }
  for (const times of groups.values()) times.sort((a, b) => a - b);
  return groups;
}

/** How op compares with its group: `{ ratio, median, peers }`, or null when it cannot be judged. */
function slowdown(op, groups) {
  const times = groups.get(peerKey(op));
  if (!times || times.length < OUTLIER_MIN_PEERS || !op.total_us) return null;
  const mid = times.length >> 1;
  const median = times.length % 2 ? times[mid] : (times[mid - 1] + times[mid]) / 2;
  return median > 0 ? { ratio: op.total_us / median, median, peers: times.length } : null;
}

function slowdownCell(op, s) {
  if (!s) {
    const td = numCell('—');
    if (isCompleted(op)) td.title = `Fewer than ${OUTLIER_MIN_PEERS} comparable operations to judge it by`;
    return td;
  }
  const td = el('td', s.ratio >= OUTLIER_RATIO ? 'num outcome warning' : 'num', `${s.ratio.toFixed(1)}×`);
  const range = bucketRange(sizeBucket(op.bytes));
  td.title = `Median of ${s.peers} completed ${op.label} operations via ${op.via}`
    + `${range ? ` of ${range}` : ' without a payload'}: ${fmtUs(Math.round(s.median))}`;
  return td;
}

/**
 * The newest operations that did not complete, newest first, then the
 * completed ones that took longest compared with their group, most unusual
 * first.
 */
function outlierOps(ops, groups) {
  const failed = ops.filter((op) => !isCompleted(op)).slice(-PERF_OUTLIERS).reverse();
  const slow = ops.filter(isCompleted)
    .map((op) => [op, slowdown(op, groups)])
    .filter(([, s]) => s && s.ratio >= OUTLIER_RATIO)
    .sort(([, a], [, b]) => b.ratio - a.ratio)
    .slice(0, PERF_OUTLIERS)
    .map(([op]) => op);
  return failed.concat(slow);
}

function renderPerfOps(ops) {
  const table = document.getElementById('perf-ops');
  const all = perf.showAllOps;
  // Groups from every held operation, not only the selected clients' ones.
  const groups = peerGroups(perf.ops);
  const failedHeld = ops.filter((op) => !isCompleted(op)).length;
  const rows = all ? ops.slice(-PERF_OP_ROWS).reverse() : outlierOps(ops, groups);

  document.getElementById('perf-ops-title').textContent = all ? 'Recent operations' : 'Unusually slow and failed operations';
  document.getElementById('perf-op-count').textContent = all || rows.length === ops.length
    ? ops.length
    : `${rows.length} of ${ops.length}`;
  const toggle = document.getElementById('perf-ops-all');
  toggle.textContent = all ? 'show unusual only' : `show all ${ops.length}`;
  toggle.hidden = !all && rows.length === ops.length;
  document.getElementById('perf-ops-note').textContent = all
    ? `Newest first${ops.length > PERF_OP_ROWS ? `, the latest ${PERF_OP_ROWS} of them` : ''}; `
      + 'the chart plots every one. Select a row, or a dot on the chart, for its breakdown.'
    : `The newest ${PERF_OUTLIERS} operations that failed or were aborted`
      + `${failedHeld > PERF_OUTLIERS ? ` (of ${failedHeld})` : ''}, then up to ${PERF_OUTLIERS} that took at `
      + `least ${OUTLIER_RATIO}× the median of comparable ones: same kind, same backend, a payload of about the `
      + `same size, at least ${OUTLIER_MIN_PEERS} of them. Select a row, or a dot on the chart, for its breakdown.`;

  if (!ops.length) {
    document.getElementById('perf-ops-note').textContent = '';
    emptyRow(table, 13, perf.selected.length ? 'no operations from the selected clients' : 'no operations measured yet');
    return;
  }
  if (!rows.length) {
    emptyRow(table, 13, `none failed, and none took ${OUTLIER_RATIO}× as long as comparable ones`);
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const op of rows) {
    const tr = el('tr');
    tr.dataset.seq = op.seq;

    const peer = el('td', null, orDash(op.peer));
    peer.title = op.peer;

    tr.append(
      el('td', 'col-time', fmtStamp(op.unix_ms)),
      el('td', null, op.label),
      peer,
      numCell(fmtUs(op.total_us)),
      slowdownCell(op, isCompleted(op) ? slowdown(op, groups) : null),
      numCell(op.receive_us ? fmtUs(op.receive_us) : '—'),
      backendCell(op.backend_us, op.archive, op.dicomweb, op.dimse),
      numCell(fmtUs(op.gateway_us)),
      numCell(fmtUs(op.delivery_us)),
      numCell(fmtUs(op.first_us)),
      numCell(op.instances || '—'),
      numCell(fmtBytes(op.bytes)),
      outcomeCell(op.outcome),
    );
    body.appendChild(tr);
  }
}

// ── Performance chart ───────────────────────────────────────────────────────
//
// One dot per operation: when it finished on x, its total latency on a log
// scale on y — a C-ECHO and a study retrieve differ by five orders of
// magnitude. Colour is the frontend protocol, or the client when two or more
// are selected; an operation that did not complete is drawn hollow, so the
// distinction never rests on colour alone.
//
// Where dots would pile up, each interval shows a band instead — median line,
// p50–p95 shading — and only the operations slower than their interval's p95
// and the failed ones stay dots. Either as one chart, or one small chart per
// client on shared axes.

function svgEl(tag, attrs, className) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [name, value] of Object.entries(attrs)) node.setAttribute(name, value);
  if (className) node.setAttribute('class', className);
  return node;
}

function legendItem(dotClass, text) {
  const item = el('span', 'legend-item');
  item.append(el('span', dotClass), el('span', null, text));
  return item;
}

function opEnd(op) {
  return op.unix_ms + op.total_us / 1000;
}

/** Time and latency ranges covering `ops`, shared by every plot drawn from them. */
function chartDomain(ops) {
  const now = perf.report.now_unix_ms;
  let start = now - 60000; // at least a minute, so a single burst is not stretched edge to edge
  let end = now;
  let min = Infinity;
  let max = 1;
  for (const op of ops) {
    const e = opEnd(op);
    start = Math.min(start, e);
    end = Math.max(end, e);
    min = Math.min(min, Math.max(op.total_us, 1));
    max = Math.max(max, op.total_us);
  }
  const lo = Math.floor(Math.log10(Number.isFinite(min) ? min : 1));
  const hi = Math.max(lo + 1, Math.ceil(Math.log10(max)));
  return { start, end, lo, hi };
}

/** The nearest rank `q` of sorted `values`. */
function rank(values, q) {
  return values[Math.min(values.length - 1, Math.max(0, Math.ceil(q * values.length) - 1))];
}

/**
 * Median and p95 of the completed operations per interval, and which
 * operations stay dots: the failed ones, those slower than their interval's
 * p95, and all of an interval too thin for a band.
 */
function latencyBands(ops, domain, plotW) {
  const count = Math.max(8, Math.round(plotW / BAND_PX));
  const span = domain.end - domain.start;
  const bucketOf = (op) => Math.min(count - 1, Math.floor(((opEnd(op) - domain.start) / span) * count));
  const totals = Array.from({ length: count }, () => []);
  for (const op of ops) if (isCompleted(op)) totals[bucketOf(op)].push(op.total_us);

  const bands = new Array(count).fill(null);
  totals.forEach((values, i) => {
    if (values.length < BAND_MIN_OPS) return;
    values.sort((a, b) => a - b);
    bands[i] = { p50: rank(values, 0.5), p95: rank(values, 0.95) };
  });
  const dot = ops.map((op) => {
    const band = bands[bucketOf(op)];
    return !isCompleted(op) || !band || op.total_us > band.p95;
  });
  return { count, bands, dot };
}

/** Each unbroken run of intervals as a step-shaped band with its median. */
function drawBands(svg, { count, bands }, domain, x, y) {
  const edge = (i) => x(domain.start + ((domain.end - domain.start) * i) / count);
  let run = [];
  const flush = () => {
    if (!run.length) return;
    const top = run.flatMap((i) => [[edge(i), y(bands[i].p95)], [edge(i + 1), y(bands[i].p95)]]);
    const mid = run.flatMap((i) => [[edge(i), y(bands[i].p50)], [edge(i + 1), y(bands[i].p50)]]);
    const shape = [...top, ...mid.slice().reverse()].map(([px, py]) => `${px},${py}`).join(' ');
    svg.appendChild(svgEl('polygon', { points: shape }, 'chart-band'));
    svg.appendChild(svgEl('polyline', { points: mid.map(([px, py]) => `${px},${py}`).join(' ') }, 'chart-median'));
    run = [];
  };
  for (let i = 0; i < count; i += 1) {
    if (bands[i]) run.push(i);
    else flush();
  }
  flush();
}

/**
 * Axes and dots of `ops` into `svg`, laid out `width` wide on `domain`.
 * Returns the dots drawn, for hover and click, and whether it drew bands.
 */
function drawScatter(svg, ops, domain, { width, height, m, xTicks, colourOf, empty }) {
  svg.setAttribute('viewBox', `0 0 ${width} ${height}`);
  svg.setAttribute('width', width);
  svg.setAttribute('height', height);
  svg.replaceChildren();

  const plotW = Math.max(1, width - m.left - m.right);
  const plotH = height - m.top - m.bottom;
  const { start, end, lo, hi } = domain;
  const x = (ms) => m.left + ((ms - start) / (end - start)) * plotW;
  const y = (us) => m.top + plotH - ((Math.log10(Math.max(us, 1)) - lo) / (hi - lo)) * plotH;

  for (let decade = lo; decade <= hi; decade += 1) {
    const yy = y(10 ** decade);
    svg.appendChild(svgEl('line', { x1: m.left, x2: width - m.right, y1: yy, y2: yy },
      decade === lo ? 'chart-axis' : 'chart-grid'));
    const label = svgEl('text', { x: m.left - 8, y: yy + 4, 'text-anchor': 'end' }, 'chart-tick');
    label.textContent = fmtDecade(10 ** decade);
    svg.appendChild(label);
  }
  for (let i = 0; i <= xTicks; i += 1) {
    const ms = start + ((end - start) * i) / xTicks;
    const anchor = i === 0 ? 'start' : i === xTicks ? 'end' : 'middle';
    const label = svgEl('text', { x: x(ms), y: height - 8, 'text-anchor': anchor }, 'chart-tick');
    label.textContent = fmtAxisTime(ms, domain);
    svg.appendChild(label);
  }

  if (!ops.length) {
    const note = svgEl('text', { x: m.left + plotW / 2, y: m.top + plotH / 2, 'text-anchor': 'middle' }, 'chart-empty');
    note.textContent = empty;
    svg.appendChild(note);
    return { points: [], dense: false };
  }

  const dense = ops.length > plotW * DENSE_DOTS_PER_PX;
  let drawn = null;
  if (dense) {
    const bands = latencyBands(ops, domain, plotW);
    drawBands(svg, bands, domain, x, y);
    drawn = bands.dot;
  }

  // Completed operations first, so a failure is never buried under them.
  const order = ops.map((_, i) => i)
    .filter((i) => !drawn || drawn[i])
    .sort((a, b) => Number(!isCompleted(ops[a])) - Number(!isCompleted(ops[b])));
  const points = [];
  for (const i of order) {
    const op = ops[i];
    const end = opEnd(op);
    const cx = x(end);
    const cy = y(op.total_us);
    const dot = svgEl('circle', { cx, cy, r: 4 },
      `chart-dot ${colourOf(op)}${isCompleted(op) ? '' : ' hollow'}`);
    svg.appendChild(dot);
    points.push({ cx, cy, op, dot, end });
  }
  return { points, dense };
}

/**
 * The key: protocols, or the selected clients when they are the colours;
 * hollow for failures; the band when one is drawn.
 */
function renderPerfLegend(ops, byClient, dense) {
  const legend = document.getElementById('perf-legend');
  clear(legend);
  if (byClient) {
    for (const id of perf.selected) {
      if (perf.clientSlots.has(id)) legend.appendChild(legendItem(`legend-dot ${clientClass(id)}`, clientLabel(id)));
    }
    const others = perf.selected.filter((id) => !perf.clientSlots.has(id)).length;
    if (others) {
      legend.appendChild(legendItem('legend-dot client-other',
        `${others} more selected ${others === 1 ? 'client' : 'clients'}`));
    }
  } else {
    const present = PROTOCOLS.filter((p) => ops.some((op) => op.protocol === p.id));
    // A single protocol is named by the filter; a key earns its place at two.
    if (present.length > 1) {
      for (const p of present) legend.appendChild(legendItem(`legend-dot ${p.id}`, p.label));
    }
  }
  if (ops.some((op) => !isCompleted(op))) {
    legend.appendChild(legendItem('legend-dot hollow', 'failed or aborted'));
  }
  if (dense) {
    legend.appendChild(legendItem('legend-band',
      'median and p50–p95 per interval; slower operations and failures as dots'));
  }
}

function renderPerfCharts(ops) {
  hidePerfTooltip();
  perf.chartPoints = new Map();
  const multiples = perf.chartMode === 'clients';
  document.getElementById('perf-chart').hidden = multiples;
  document.getElementById('perf-multiples').hidden = !multiples;
  if (multiples) renderPerfMultiples(ops);
  else renderPerfChart(ops);
}

function renderPerfChart(ops) {
  const container = document.getElementById('perf-chart');
  const svg = document.getElementById('perf-svg');
  const width = container.clientWidth;
  // A hidden tab measures as zero; the tab redraws on its next poll.
  if (!width || !perf.report) return;

  // A colour per client once there are two to tell apart.
  const byClient = perf.selected.length > 1;
  const { points, dense } = drawScatter(svg, ops, chartDomain(ops), {
    width,
    height: 260,
    m: { top: 12, right: 16, bottom: 28, left: 64 },
    xTicks: 4,
    colourOf: byClient ? (op) => clientClass(op.client) : (op) => op.protocol,
    empty: 'no operations to plot',
  });
  perf.chartPoints.set(svg, points);
  renderPerfLegend(ops, byClient, dense);
}

/**
 * One small chart per client, on the same time and latency axes so they
 * compare at a glance: the selected clients, or every client shown.
 */
function renderPerfMultiples(ops) {
  const grid = document.getElementById('perf-multiples-grid');
  const width = grid.clientWidth;
  if (!width || !perf.report) return;

  const byClient = new Map();
  for (const op of ops) {
    if (!byClient.has(op.client)) byClient.set(op.client, []);
    byClient.get(op.client).push(op);
  }
  const protocol = document.getElementById('perf-protocol').value;
  const recent = (id) => {
    const client = perf.clientById.get(id);
    return client ? opCount(client.recent) : 0;
  };
  const ids = perf.selected.length
    ? perf.selected.filter((id) => perf.clientById.has(id))
    : perf.report.clients
      .filter((c) => protocol === 'all' || c.protocols.includes(protocol))
      .sort((a, b) => recent(b.id) - recent(a.id) || b.last_unix_ms - a.last_unix_ms)
      .map((c) => c.id);

  clear(grid);
  if (!ids.length) {
    grid.appendChild(el('p', 'perf-note', 'no clients to plot'));
    renderPerfLegend(ops, false, false);
    return;
  }

  const gap = 12;
  const columns = Math.max(1, Math.floor((width + gap) / (PANEL_MIN_WIDTH + gap)));
  grid.style.gridTemplateColumns = `repeat(${columns}, minmax(0, 1fr))`;
  // Less the panel's 1 px border on either side.
  const panelWidth = Math.floor((width - gap * (columns - 1)) / columns) - 2;
  const domain = chartDomain(ops);
  let dense = false;
  for (const id of ids) {
    const client = perf.clientById.get(id);
    const own = byClient.get(id) || [];
    const panel = el('div', 'perf-panel');
    const title = el('button', 'perf-panel-title');
    title.type = 'button';
    title.dataset.client = id;
    title.title = 'Show only this client, on one chart';
    title.appendChild(el('span', 'perf-panel-name', client.label));
    const role = CLIENT_ROLES[client.role] ? CLIENT_ROLES[client.role][0] : client.role;
    title.appendChild(el('span', 'perf-panel-meta',
      `${role} · ${own.length} ${own.length === 1 ? 'operation' : 'operations'}`));
    const svg = svgEl('svg', { role: 'img', 'aria-label': `Total latency of ${client.label}'s operations over time` });
    panel.append(title, svg);
    grid.appendChild(panel);

    const drawnPanel = drawScatter(svg, own, domain, {
      width: panelWidth,
      height: 150,
      m: { top: 8, right: 10, bottom: 24, left: 56 },
      xTicks: 2,
      colourOf: (op) => op.protocol,
      empty: 'no operations shown',
    });
    perf.chartPoints.set(svg, drawnPanel.points);
    dense = dense || drawnPanel.dense;
  }
  renderPerfLegend(ops, false, dense);
}

/** The plot under the pointer and its dot nearest to it, if within reach. */
function nearestPoint(ev) {
  const svg = ev.target.closest ? ev.target.closest('svg') : null;
  const points = svg ? perf.chartPoints.get(svg) : null;
  if (!points) return null;
  const rect = svg.getBoundingClientRect();
  const px = ev.clientX - rect.left;
  const py = ev.clientY - rect.top;
  // Near is enough: nobody reliably lands on an 8 px dot.
  let best = null;
  let bestDistance = 24 * 24;
  for (const point of points) {
    const d = (point.cx - px) ** 2 + (point.cy - py) ** 2;
    if (d <= bestDistance) {
      best = point;
      bestDistance = d;
    }
  }
  return best && { ...best, svg };
}

function perfHover(ev) {
  const box = ev.currentTarget;
  const point = nearestPoint(ev);
  if (perf.active && (!point || perf.active.dot !== point.dot)) perf.active.dot.classList.remove('active');
  perf.active = point;

  const tip = box.querySelector('.perf-tooltip');
  if (!point) {
    tip.hidden = true;
    return;
  }
  point.dot.classList.add('active');

  const { op } = point;
  clear(tip);
  tip.appendChild(el('strong', null, fmtUs(op.total_us)));
  tip.appendChild(el('div', null, `${op.label} · ${protocolLabel(op.protocol)}`));
  if (op.sop_classes.length === 1) {
    tip.appendChild(el('div', 'muted', op.sop_classes[0].name || op.sop_classes[0].uid));
  } else if (op.sop_classes.length > 1) {
    tip.appendChild(el('div', 'muted', `${op.sop_classes.length} SOP classes`));
  }
  tip.appendChild(el('div', 'muted', `${orDash(op.peer)} · ${fmtStamp(point.end)}`));
  if (op.outcome !== 'success') {
    tip.appendChild(el('div', `outcome ${op.outcome}`, outcomeLabel(op.outcome)));
  }
  tip.hidden = false;

  // The dot's place in the box the tooltip is positioned in.
  const boxRect = box.getBoundingClientRect();
  const svgRect = point.svg.getBoundingClientRect();
  const cx = point.cx + svgRect.left - boxRect.left;
  const cy = point.cy + svgRect.top - boxRect.top;
  const right = cx + 14;
  const left = right + tip.offsetWidth > box.clientWidth ? cx - 14 - tip.offsetWidth : right;
  tip.style.left = `${Math.max(0, left)}px`;
  tip.style.top = `${Math.max(0, cy - tip.offsetHeight / 2)}px`;
}

function hidePerfTooltip() {
  if (perf.active) perf.active.dot.classList.remove('active');
  perf.active = null;
  for (const tip of document.querySelectorAll('.perf-tooltip')) tip.hidden = true;
}

function showPerfDetail(seq) {
  const op = perf.ops.find((o) => o.seq === seq);
  if (!op) return;

  const fields = resetDetailModal(`${op.label} · ${fmtUs(op.total_us)}`, op.request_rows > 0);

  const status = statusText(op);
  const rows = [
    ['Started', new Date(op.unix_ms).toLocaleString()],
    ['Protocol', protocolLabel(op.protocol)],
    ['Backend', op.via],
    [op.kind === 'send_rs' ? 'Destination' : 'Peer', orDash(op.peer)],
    ['Client', clientLabel(op.client)],
    ['Association', op.assoc_id === null ? '—' : op.assoc_id],
    ['Outcome', status ? `${outcomeLabel(op.outcome)} (status ${status})` : outcomeLabel(op.outcome)],
  ];

  // What it was about — only what the operation named or moved, so a study
  // retrieve shows its study and its SOP classes but no single instance.
  if (op.study_uid) rows.push(['Study UID', op.study_uid]);
  if (op.series_uid) rows.push(['Series UID', op.series_uid]);
  if (op.sop_instance_uid) rows.push(['SOP instance', op.sop_instance_uid]);
  if (op.sop_classes.length) {
    rows.push([op.sop_classes.length === 1 ? 'SOP class' : 'SOP classes', sopClassLines(op.sop_classes)]);
  }

  // Size per instance is what tells a heavy RT Dose from a light RT Plan.
  const perInstance = op.sop_classes.length && op.instances > 1 && op.bytes
    ? ` · ${fmtBytes(op.bytes / op.instances)} per instance`
    : '';
  rows.push(
    ['First result after', fmtUs(op.first_us)],
    ['Instances', op.instances || '—'],
    ['Size', `${fmtBytes(op.bytes)}${perInstance}`],
  );

  const dw = op.dicomweb;
  if (dw) {
    const retries = dw.retries ? ` · ${dw.retries} ${dw.retries === 1 ? 'retry' : 'retries'}` : '';
    rows.push(['Backend requests', `${dw.requests}${retries}`]);
    if (dw.bytes_in) rows.push(['Downloaded', transferText(dw.bytes_in, dw.download_us, 'while downloading')]);
    if (dw.bytes_out) rows.push(['Uploaded', transferText(dw.bytes_out, dw.upload_us, 'while uploading')]);
  }
  const dim = op.dimse;
  if (dim) {
    rows.push(['Backend requests',
      `${dim.associations} ${dim.associations === 1 ? 'association' : 'associations'}`]);
    if (dim.bytes_in) rows.push(['Received', transferText(dim.bytes_in, dim.stream_us, 'while streaming')]);
    if (dim.bytes_out) rows.push(['Sent', transferText(dim.bytes_out, dim.send_us, 'while sending')]);
  }

  let requestsField = null;
  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    const dd = el('dd');
    if (value instanceof Node) dd.appendChild(value);
    else dd.textContent = String(value);
    fields.appendChild(dd);
    if (label === 'Backend requests') requestsField = dd;
  }

  renderBreakdown(op);
  document.getElementById('detail').hidden = false;
  if (dw || dim) loadOpRequests(op, requestsField);
}

/** `110 MB · 85 MB/s while downloading`. */
function transferText(bytes, us, what) {
  const rate = fmtRate(bytes, us, 1e6);
  return rate === '—' ? fmtBytes(bytes) : `${fmtBytes(bytes)} · ${rate} MB/s ${what}`;
}

/**
 * The operation's backend requests, fetched when its dialog opens: the counts
 * by kind for the Backend requests field, and the kept rows as a table with a
 * waterfall on the operation's timeline.
 */
async function loadOpRequests(op, requestsField) {
  perf.detailSeq = op.seq;
  const box = document.getElementById('detail-requests');
  let data;
  try {
    const res = await api(`api/perf/ops/${op.seq}/requests?generation=${perf.report.generation}`);
    if (perf.detailSeq !== op.seq) return;
    if (!res || !res.ok) {
      box.appendChild(el('p', 'perf-note', res && res.status === 404
        ? 'Request details are no longer held: the operation has left the record, or measurements were reset.'
        : 'Request details are unavailable.'));
      box.hidden = false;
      return;
    }
    data = await res.json();
  } catch (_) {
    return;
  }
  if (perf.detailSeq !== op.seq) return;

  // Counts by kind are exact only when every request kept its row.
  if (requestsField && !data.rows_dropped && !data.rows_evicted && data.rows.length) {
    const byKind = new Map();
    for (const row of data.rows) byKind.set(row.label, (byKind.get(row.label) || 0) + 1);
    const retries = op.dicomweb ? op.dicomweb.retries : 0;
    requestsField.textContent = [...byKind].map(([label, n]) => `${n} ${label}`).join(' + ')
      + (retries ? ` · ${retries} ${retries === 1 ? 'retry' : 'retries'}` : '');
  }

  if (data.rows_evicted) {
    box.appendChild(el('p', 'perf-note', 'Request details are no longer held; the phases above still are.'));
    box.hidden = false;
    return;
  }
  if (!data.rows.length) return;
  renderRequestRows(box, op, data);
  box.hidden = false;
}

// A request's outcome as the tab's outcome colours show it.
const REQUEST_OUTCOME_CLASS = { ok: 'success', failed: 'failure', aborted: 'aborted' };

// Waterfall segments: class, legend name, and the name for a DIMSE operation,
// in the order they occur.
const WATERFALL_SEGMENTS = [
  ['queued', 'waiting for a connection', 'permit and handshake'],
  ['upload', 'upload', 'send'],
  ['server', 'server', 'wait'],
  ['download', 'download', 'stream'],
];

// One DIMSE operation on one association, rather than one HTTP request: the
// same segments stand for other things.
const DIMSE_REQUEST_KINDS = new Set(['c_echo', 'c_find', 'c_get', 'c_move', 'c_store']);

function segmentName(cls, dimse) {
  const segment = WATERFALL_SEGMENTS.find(([c]) => c === cls);
  return dimse ? segment[2] : segment[1];
}

/** The spans of one request on the operation's clock, as [class, from, to]. */
function requestSegments(row) {
  const dimse = DIMSE_REQUEST_KINDS.has(row.kind);
  const sent = row.sent_us === null ? row.done_us : row.sent_us;
  const headers = row.headers_us === null ? row.done_us : row.headers_us;
  // Building a request takes microseconds; only a real wait for a connection
  // — or, for DIMSE, for a permit and a handshake — is worth a segment.
  const segments = sent - row.queued_us >= 1000 ? [['queued', row.queued_us, sent]] : [];
  if (row.uploaded_us !== null) {
    segments.push(['upload', sent, row.uploaded_us], ['server', row.uploaded_us, headers]);
  } else if (dimse && row.bytes_out > 0) {
    // A C-STORE's first response is its C-STORE-RSP, so the whole of it is a send.
    segments.push(['upload', sent, headers]);
  } else {
    segments.push(['server', sent, headers]);
  }
  // A STOW-RS or echo answer is not read, so nothing downloads.
  if (row.bytes_in > 0) segments.push(['download', headers, row.done_us]);
  return segments.filter(([, from, to]) => to > from);
}

/**
 * A long request path by its last segment: the instance or level it asks
 * for, which the UIDs before it would push out of the cell.
 */
function shortPath(path) {
  const cut = path.indexOf('?');
  const route = cut < 0 ? path : path.slice(0, cut);
  if (route.length <= 48) return path;
  return `…/${route.slice(route.lastIndexOf('/') + 1)}${cut < 0 ? '' : path.slice(cut)}`;
}

function renderRequestRows(box, op, data) {
  box.appendChild(el('h4', null, 'Backend requests'));
  if (data.rows_dropped) {
    box.appendChild(el('p', 'perf-note',
      `Showing ${data.rows.length} of ${data.requests}: failed and retried ones first, then the slowest.`));
  }

  const dimse = data.rows.every((row) => DIMSE_REQUEST_KINDS.has(row.kind));
  const legend = el('div', 'perf-legend');
  const present = new Set(data.rows.flatMap((row) => requestSegments(row).map(([cls]) => cls)));
  for (const [cls] of WATERFALL_SEGMENTS) {
    if (present.has(cls)) legend.appendChild(legendItem(`legend-swatch wf-${cls}`, segmentName(cls, dimse)));
  }
  box.appendChild(legend);

  const table = el('table', 'ctx-table req-table');
  const head = el('tr');
  for (const [text, cls, title] of [
    ['Timeline', 'wf-col', 'On the operation\'s timeline, from its start to its end'],
    ['Request', null, null],
    ['Status', null, null],
    ['Retries', 'num', null],
    [dimse ? 'Response' : 'Headers', 'num', dimse
      ? 'The PACS\'s first response after the request was sent'
      : 'Response headers after the first attempt was sent'],
    ['Duration', 'num', 'From queued to read to the end'],
    ['Size', 'num', null],
  ]) {
    const th = el('th', cls, text);
    if (title) th.title = title;
    head.appendChild(th);
  }
  table.appendChild(el('thead')).appendChild(head);

  const total = Math.max(op.total_us, 1);
  const tbody = el('tbody');
  for (const row of data.rows) {
    const tr = el('tr');
    const segments = requestSegments(row);

    const track = el('div', 'wf-track');
    for (const [cls, from, to] of segments) {
      const seg = el('span', `wf-seg wf-${cls}`);
      seg.style.left = `${Math.min(100, (100 * from) / total).toFixed(2)}%`;
      seg.style.width = `${Math.min(100, (100 * (to - from)) / total).toFixed(2)}%`;
      track.appendChild(seg);
    }
    const timeline = el('td', 'wf-col');
    timeline.appendChild(track);
    timeline.title = segments.map(([cls, from, to]) => `${segmentName(cls, dimse)} ${fmtUs(to - from)}`)
      .join(' · ') + ` — from ${fmtUs(row.queued_us)} after the operation started`;

    const request = el('td', 'req-path');
    request.appendChild(el('span', 'req-kind', `${row.label} ${row.method} `));
    request.appendChild(el('span', 'req-url', shortPath(row.path)));
    request.title = `${row.method} ${row.path}`;

    const statusText = row.status === null
      ? '—'
      : DIMSE_REQUEST_KINDS.has(row.kind)
        ? `0x${row.status.toString(16).toUpperCase().padStart(4, '0')}`
        : String(row.status);
    const status = el('td', `outcome ${REQUEST_OUTCOME_CLASS[row.outcome]}`,
      row.error || (row.outcome === 'aborted' ? `${statusText} · not read to the end` : statusText));
    if (row.error) status.title = row.error;

    const headers = row.headers_us !== null && row.sent_us !== null ? row.headers_us - row.sent_us : null;
    tr.append(
      timeline,
      request,
      status,
      el('td', 'num', row.retries || '—'),
      el('td', 'num', fmtUs(headers)),
      el('td', 'num', fmtUs(row.done_us - row.queued_us)),
      el('td', 'num', fmtBytes(row.bytes_in || row.bytes_out)),
    );
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  box.appendChild(table);
}

/** One line per SOP class: its standard name where known, how many, its UID. */
function sopClassLines(classes) {
  const box = el('div', 'sop-classes');
  for (const c of classes) {
    const line = el('div', null, c.name || c.uid);
    if (classes.length > 1 || c.count > 1) line.appendChild(el('span', 'sop-count', ` × ${c.count}`));
    if (c.name) line.appendChild(el('span', 'sop-uid', c.uid));
    box.appendChild(line);
  }
  return box;
}

/** Where the operation's time went, one bar per part of the total. */
function renderBreakdown(op) {
  const box = document.getElementById('detail-breakdown');
  clear(box);
  const parts = [
    ['Receive', op.receive_us, 'Receiving the request payload'],
    ['Backend', op.backend_us, 'Waiting on the backend'],
  ];
  if (op.archive) {
    // Measured inside the archive's own worker threads. For a retrieve of many
    // instances, files are read ahead while earlier ones are still delivered,
    // so these can add up to more than the backend wait above.
    parts.push(
      ['database', op.archive.db_us, 'SQLite: a connection from the pool, then the query or insert', true],
      ['files', op.archive.file_us, 'Reading or writing the instance files', true],
      ['thread wait', op.archive.queue_us, 'Waiting for a worker thread to start the archive task', true],
      ['resume', op.archive.resume_us,
        'The archive result was ready; waiting for the request to be scheduled again to pick it up', true],
    );
  }
  if (op.dicomweb) {
    // Wall time with at least one request in the phase; parallel requests
    // overlap, so these can add up to more than the backend wait above.
    for (const [key, , name, hint] of DICOMWEB_PHASES) {
      if (op.dicomweb[key] > 0) parts.push([name, op.dicomweb[key], hint, true]);
    }
  }
  if (op.dimse) {
    // As above, per association: a parallel retrieve overlaps them.
    for (const [key, , name, hint] of DIMSE_PHASES) {
      if (op.dimse[key] > 0) parts.push([name, op.dimse[key], hint, true]);
    }
  }
  if (op.script_us != null) {
    parts.push(['Script', op.script_us,
      'Pipeline script hooks: on_receive before the response, on_stored after it (it holds up the next request)']);
  }
  parts.push(
    ['Gateway', op.gateway_us, 'Decoding, transcoding, encoding and scheduling in the gateway'],
    ['Delivery', op.delivery_us, 'Writing the response to the requester or destination'],
  );
  const total = Math.max(op.total_us, 1);
  for (const [label, us, hint, sub] of parts) {
    const share = (100 * us) / total;
    const row = el('div', sub ? 'breakdown-row sub' : 'breakdown-row');
    row.title = hint;
    const track = el('span', 'breakdown-track');
    const bar = el('span', 'breakdown-bar');
    bar.style.width = `${Math.min(100, share).toFixed(1)}%`;
    track.appendChild(bar);
    row.append(
      el('span', 'breakdown-label', label),
      track,
      el('span', 'breakdown-value', `${fmtUs(us)} · ${Math.round(share)} %`),
    );
    box.appendChild(row);
  }
  box.hidden = false;
}

async function resetPerf() {
  if (!window.confirm('Discard all performance measurements of this instance?')) return;
  try {
    const res = await api('api/perf/reset', { method: 'POST' });
    if (!res) return;
    if (!res.ok) {
      const body = await res.json().catch(() => ({}));
      window.alert(body.error || `Reset failed (${res.status})`);
      return;
    }
  } catch (e) {
    window.alert(`Reset failed: ${e}`);
    return;
  }
  loadPerf();
}

// ── SOP classes ─────────────────────────────────────────────────────────────
//
// From /api/sop-classes, polled only while the tab is open, like Performance.
// Which half applies comes from the hello: learned classes and recoveries with
// a DIMSE backend retrieving by C-GET, refused and not-offered classes with a
// DIMSE frontend.

const SOP_POLL_MS = 5000;

const SOP_REFUSAL_REASONS = {
  abstract_syntax_not_supported: 'SOP class not accepted',
  transfer_syntaxes_not_supported: 'transfer syntax not accepted',
};

const sopClasses = { timer: null, loading: false };

function setSopClassesPolling(on) {
  clearInterval(sopClasses.timer);
  sopClasses.timer = null;
  if (!on) return;
  loadSopClasses();
  sopClasses.timer = setInterval(loadSopClasses, SOP_POLL_MS);
}

async function loadSopClasses() {
  if (sopClasses.loading || document.hidden) return;
  sopClasses.loading = true;
  const note = document.getElementById('sop-note');
  try {
    const res = await api('api/sop-classes');
    if (!res) return;
    if (!res.ok) {
      note.textContent = `unavailable (${res.status})`;
      return;
    }
    renderSopClasses(await res.json());
  } catch (_) {
    note.textContent = 'unavailable';
  } finally {
    sopClasses.loading = false;
  }
}

/** Date and time to the minute: learned classes are kept for months. */
function fmtDateTime(unixMs) {
  const d = new Date(unixMs);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

function uidCell(uid) {
  const td = el('td', 'uid', uid);
  td.title = uid;
  return td;
}

function sopNameCell(name) {
  return el('td', name ? null : 'muted', name || 'private or unknown');
}

function fillRows(table, colspan, rows, emptyText, buildRow) {
  if (!rows.length) {
    emptyRow(table, colspan, emptyText);
    return;
  }
  const body = table.tBodies[0];
  clear(body);
  for (const row of rows) body.appendChild(buildRow(row));
}

function renderSopClasses(report) {
  const cfg = state.hello ? state.hello.cfg : {};
  const backend = Boolean(cfg.sop_classes_learned);
  const frontend = Boolean(cfg.sop_classes_negotiation);
  document.getElementById('sop-backend').hidden = !backend;
  document.getElementById('sop-frontend').hidden = !frontend;

  const notes = [];
  if (backend && report.capacity !== null && report.capacity !== undefined) {
    notes.push(`${report.learned.length} of ${report.capacity} places for learned classes in use.`);
  }
  if (frontend) notes.push('Refusals and unsent instances are counted since the instance started.');
  document.getElementById('sop-note').textContent = notes.join(' ');

  if (backend) {
    document.getElementById('sop-learned-count').textContent = report.learned.length;
    fillRows(document.getElementById('sop-learned'), 7, report.learned, 'none learned', (entry) => {
      const tr = el('tr');
      tr.appendChild(uidCell(entry.uid));
      tr.appendChild(sopNameCell(entry.name));
      tr.appendChild(el('td', null, fmtDateTime(entry.first_learned_unix * 1000)));
      tr.appendChild(el('td', null, fmtDateTime(entry.last_needed_unix * 1000)));
      tr.appendChild(numCell(entry.recoveries));
      tr.appendChild(numCell(entry.instances));
      const action = el('td');
      const forget = el('button', null, 'forget');
      forget.type = 'button';
      forget.dataset.uid = entry.uid;
      action.appendChild(forget);
      tr.appendChild(action);
      return tr;
    });

    document.getElementById('sop-recovery-count').textContent = report.recoveries.length;
    fillRows(document.getElementById('sop-recoveries'), 6, report.recoveries, 'no recoveries since start', (r) => {
      const tr = el('tr');
      tr.appendChild(el('td', null, fmtDateTime(r.unix_ms)));
      tr.appendChild(uidCell(r.scope_uid));
      tr.appendChild(numCell(r.missing));
      tr.appendChild(el('td', null, r.unproposed_classes.map((c) => c.name || c.uid).join(', ')));
      tr.appendChild(numCell(r.recovered));
      tr.appendChild(el('td', r.still_failed ? 'num outcome failure' : 'num', r.still_failed));
      return tr;
    });
  }

  if (frontend) {
    document.getElementById('sop-refused-count').textContent = report.refused.length;
    fillRows(document.getElementById('sop-refused'), 7, report.refused, 'none refused since start', (r) => {
      const tr = el('tr');
      tr.appendChild(el('td', null, orDash(r.peer_aet)));
      tr.appendChild(el('td', null, r.peer_addr));
      tr.appendChild(uidCell(r.sop_class_uid));
      tr.appendChild(sopNameCell(r.name));
      const reason = el('td', null, SOP_REFUSAL_REASONS[r.reason] || r.reason);
      reason.title = r.reason === 'transfer_syntaxes_not_supported'
        ? 'transfer syntax not accepted; see [frontend.scp] compressed_transfer_syntaxes'
        : 'copy the UID into [frontend.scp] extra_sop_classes';
      tr.appendChild(reason);
      tr.appendChild(numCell(r.times));
      tr.appendChild(el('td', null, fmtDateTime(r.last_seen_unix_ms)));
      return tr;
    });

    document.getElementById('sop-not-offered-count').textContent = report.not_offered.length;
    fillRows(document.getElementById('sop-not-offered'), 5, report.not_offered, 'none since start', (r) => {
      const tr = el('tr');
      tr.appendChild(el('td', null, orDash(r.peer_aet)));
      tr.appendChild(uidCell(r.sop_class_uid));
      tr.appendChild(sopNameCell(r.name));
      tr.appendChild(numCell(r.instances));
      tr.appendChild(el('td', null, fmtDateTime(r.last_seen_unix_ms)));
      return tr;
    });
  }
}

async function forgetSopClass(uid) {
  if (!window.confirm(`Forget ${uid}? The next retrieve that needs it recovers it again.`)) return;
  try {
    const res = await api('api/sop-classes/forget', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ uid }),
    });
    if (!res) return;
    if (!res.ok && res.status !== 404) {
      const body = await res.json().catch(() => ({}));
      window.alert(body.error || `Forget failed (${res.status})`);
    }
  } catch (e) {
    window.alert(`Forget failed: ${e}`);
  }
  loadSopClasses();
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
  // The Associations tab lists the recorder's closed associations too.
  setPerfPolling(name === 'Performance' || name === 'Associations');
  if (name === 'Associations') renderAssocs();
  setSopClassesPolling(name === 'SOP Classes');
  setHttpRequestsPolling(name === 'Associations');
  // Once per visit, not polled: sizes change, but paging reads live anyway.
  if (name === 'Log') loadLogFiles();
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
      await api('logout', { method: 'POST' });
      toLogin();
    });
  }

  document.getElementById('log-level').addEventListener('change', rerenderLog);
  document.getElementById('logfile-select').addEventListener('change', (ev) => openLogFile(ev.target.value));
  document.getElementById('logfile-level').addEventListener('change', () => openLogFile());
  // `change` fires on Enter and on leaving the field — not per keystroke,
  // which would scan the file once per letter typed.
  document.getElementById('logfile-q').addEventListener('change', () => openLogFile());
  document.getElementById('logfile-first').addEventListener('click', () => openLogFile(null, true));
  document.getElementById('logfile-last').addEventListener('click', () => openLogFile());
  document.getElementById('logfile-older').addEventListener('click', loadOlderLogRecords);
  document.getElementById('logfile-newer').addEventListener('click', loadNewerLogRecords);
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

  document.getElementById('sop-reload').addEventListener('click', loadSopClasses);
  document.getElementById('sop-learned').addEventListener('click', (ev) => {
    const button = ev.target.closest('button[data-uid]');
    if (button) forgetSopClass(button.dataset.uid);
  });

  document.getElementById('perf-window').addEventListener('change', renderPerf);
  document.getElementById('perf-protocol').addEventListener('change', renderPerf);
  document.getElementById('perf-reset').addEventListener('click', resetPerf);

  const opFilter = document.getElementById('perf-op-filter');
  const opMenu = document.getElementById('perf-op-filter-menu');
  opMenu.addEventListener('change', (ev) => {
    const box = ev.target.closest('input[data-kind]');
    if (!box) return;
    if (box.dataset.role === 'record') setKindRecorded(box);
    else setKindsHidden([box.dataset.kind], !box.checked);
  });
  opMenu.addEventListener('click', (ev) => {
    const button = ev.target.closest('button[data-action]');
    if (!button || !perf.report) return;
    setKindsHidden(perf.report.kinds.map((k) => k.kind), button.dataset.action === 'none');
  });
  // A menu, not a disclosure: it closes when the pointer goes elsewhere.
  document.addEventListener('click', (ev) => {
    if (opFilter.open && !opFilter.contains(ev.target)) opFilter.open = false;
  });

  for (const id of ['perf-chart', 'perf-multiples']) {
    const chart = document.getElementById(id);
    chart.addEventListener('pointermove', perfHover);
    chart.addEventListener('pointerleave', hidePerfTooltip);
    chart.addEventListener('click', (ev) => {
      const title = ev.target.closest('button[data-client]');
      if (title) {
        selectOnlyClient(title.dataset.client);
        return;
      }
      const point = nearestPoint(ev);
      if (point) showPerfDetail(point.op.seq);
    });
  }
  const chartMode = document.getElementById('perf-chart-mode');
  chartMode.value = perf.chartMode;
  chartMode.addEventListener('change', () => {
    setChartMode(chartMode.value);
    renderPerf();
  });

  const phases = document.getElementById('perf-summary-phases');
  setSummaryPhases(loadStoredJson(PERF_PHASES_KEY, false) === true);
  phases.addEventListener('change', () => {
    setSummaryPhases(phases.checked);
    storeJson(PERF_PHASES_KEY, phases.checked);
  });
  document.getElementById('perf-ops-all').addEventListener('click', () => {
    perf.showAllOps = !perf.showAllOps;
    renderPerf();
  });
  initPerfSections();

  const clientTable = document.getElementById('perf-clients');
  clientTable.addEventListener('change', (ev) => {
    const box = ev.target.closest('input[data-client]');
    if (box) setClientSelected(box.dataset.client, box.checked);
  });
  // The whole row toggles, not only its box.
  clientTable.addEventListener('click', (ev) => {
    if (ev.target.closest('input')) return;
    const row = ev.target.closest('tr[data-client]');
    if (row) setClientSelected(row.dataset.client, !perf.selected.includes(row.dataset.client));
  });
  document.getElementById('perf-clients-clear').addEventListener('click', clearClientSelection);
  document.getElementById('assoc-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-id]');
    if (row) showAssocDetail(Number(row.dataset.id));
  });
  document.getElementById('assoc-direction').addEventListener('change', renderAssocs);
  document.getElementById('assoc-window').addEventListener('change', renderAssocs);
  document.getElementById('perf-assoc-link').addEventListener('click', () => selectTab('Associations'));
  document.getElementById('http-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-id]');
    if (row) showHttpRequestDetail(row.dataset.id);
  });
  document.getElementById('perf-ops').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-seq]');
    if (row) showPerfDetail(Number(row.dataset.seq));
  });
  // The chart is laid out to its container's width.
  window.addEventListener('resize', () => {
    if (perf.timer && panelShown('Performance')) renderPerf();
  });
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && perf.timer) loadPerf();
    if (!document.hidden && sopClasses.timer) loadSopClasses();
    if (!document.hidden && httpRequests.timer) loadHttpRequests();
  });

  setInterval(updateUptime, 1000);
  connect();
}

init();
