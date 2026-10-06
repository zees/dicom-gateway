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
// The Patients page (plan 32): the patient list, the edit / merge / move
// dialog with its preview, the progress of a running change, and the history
// with undo. Every value from the archive goes into the page as text, never
// as markup.

const csrf = document.getElementById('csrf').value;

const el = (id) => document.getElementById(id);

async function api(path, options = {}) {
  const headers = { 'X-CSRF-Token': csrf };
  if (options.body !== undefined) headers['Content-Type'] = 'application/json';
  const res = await fetch(path, {
    method: options.method || 'GET',
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  });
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

// ── State ───────────────────────────────────────────────────────────────────

let editable = false;
let patients = [];
const selected = new Set();       // patient IDs ticked for a merge
const expanded = new Set();       // patient IDs whose studies are shown
const studyCache = new Map();     // patient ID → studies
const selectedStudies = new Map(); // patient ID → Set of study UIDs

const shown = (v) => (v === '' ? '(none)' : v);
const joined = (list) => list.map(shown).join(' / ');

// ── Patient list ────────────────────────────────────────────────────────────

let searchTimer = null;
el('search').addEventListener('input', () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(loadPatients, 250);
});

async function loadPatients() {
  try {
    const q = el('search').value.trim();
    const data = await api(`/api/patients${q ? `?q=${encodeURIComponent(q)}` : ''}`);
    editable = data.editable;
    patients = data.patients;
    for (const id of [...selected]) if (!patients.some((p) => p.patient_id === id)) selected.delete(id);
    studyCache.clear();
    applyEditable();
    renderPatients();
  } catch (e) {
    showNotice(`Cannot list the patients: ${e.message}`, 'error');
  }
}

function applyEditable() {
  el('read-only').hidden = editable;
  for (const n of document.querySelectorAll('.edit-only')) n.hidden = !editable;
  el('merge').disabled = selected.size < 2;
}

function renderPatients() {
  const body = el('patients').tBodies[0];
  body.replaceChildren();
  el('patient-count').textContent = patients.length ? `(${patients.length})` : '';
  if (!patients.length) {
    body.append(node('tr', { class: 'empty' }, node('td', { colspan: 10, text: 'No patients.' })));
    return;
  }
  for (const p of patients) {
    const check = node('input', {
      type: 'checkbox',
      'aria-label': `Select ${p.patient_id}`,
      onclick: (ev) => ev.stopPropagation(),
      onchange: (ev) => {
        if (ev.target.checked) selected.add(p.patient_id); else selected.delete(p.patient_id);
        el('merge').disabled = selected.size < 2;
      },
    });
    check.checked = selected.has(p.patient_id);
    const edit = node('button', {
      type: 'button',
      text: 'Edit…',
      onclick: (ev) => { ev.stopPropagation(); openEdit(p); },
    });
    const row = node('tr', { class: 'patient-row', onclick: () => toggleStudies(p) },
      node('td', { class: 'edit-only' }, check),
      node('td', { class: 'mark-inconsistent', title: p.inconsistent ? 'The studies disagree' : '', text: p.inconsistent ? '⚠' : '' }),
      node('td', { class: 'mono', text: shown(p.patient_id) }),
      node('td', { text: joined(p.names) }),
      node('td', { text: joined(p.issuers) }),
      node('td', { text: joined(p.birth_dates) }),
      node('td', { text: joined(p.sexes) }),
      node('td', { class: 'num', text: String(p.studies) }),
      node('td', { class: 'num', text: String(p.instances) }),
      node('td', { class: 'edit-only' }, edit),
    );
    body.append(row);
    if (expanded.has(p.patient_id)) body.append(studiesRow(p));
  }
  applyEditable();
}

async function toggleStudies(p) {
  if (expanded.has(p.patient_id)) {
    expanded.delete(p.patient_id);
    renderPatients();
    return;
  }
  expanded.add(p.patient_id);
  if (!studyCache.has(p.patient_id)) {
    try {
      const data = await api(`/api/patients/studies?id=${encodeURIComponent(p.patient_id)}`);
      studyCache.set(p.patient_id, data.studies);
    } catch (e) {
      showNotice(`Cannot list the studies: ${e.message}`, 'error');
      expanded.delete(p.patient_id);
      return;
    }
  }
  renderPatients();
}

function studiesRow(p) {
  const studies = studyCache.get(p.patient_id) || [];
  const chosen = selectedStudies.get(p.patient_id) || new Set();
  selectedStudies.set(p.patient_id, chosen);
  const move = node('button', {
    type: 'button',
    class: 'edit-only',
    text: 'Move selected studies…',
    disabled: chosen.size === 0,
    onclick: () => openMove(p, [...chosen]),
  });
  const table = node('table', { class: 'grid studies' },
    node('thead', {}, node('tr', {},
      node('th', { class: 'edit-only' }), node('th', { text: 'Date' }), node('th', { text: 'Description' }),
      node('th', { text: 'Accession' }), node('th', { text: 'Modalities' }), node('th', { class: 'num', text: 'Instances' }),
      node('th', { text: 'Name in study' }), node('th', { text: 'Birth date' }), node('th', { text: 'Sex' }),
      node('th', { text: 'Study UID' }))));
  const tbody = node('tbody');
  for (const s of studies) {
    const box = node('input', {
      type: 'checkbox',
      'aria-label': `Select study ${s.study_instance_uid}`,
      onchange: (ev) => {
        if (ev.target.checked) chosen.add(s.study_instance_uid); else chosen.delete(s.study_instance_uid);
        move.disabled = chosen.size === 0;
      },
    });
    box.checked = chosen.has(s.study_instance_uid);
    tbody.append(node('tr', {},
      node('td', { class: 'edit-only' }, box),
      node('td', { text: s.study_date }),
      node('td', { text: s.study_description }),
      node('td', { text: s.accession_number }),
      node('td', { text: s.modalities }),
      node('td', { class: 'num', text: String(s.instances) }),
      node('td', { text: s.patient_name }),
      node('td', { text: s.patient_birth_date }),
      node('td', { text: s.patient_sex }),
      node('td', { class: 'mono uid', text: s.study_instance_uid }),
    ));
  }
  table.append(tbody);
  return node('tr', { class: 'studies-row' }, node('td', { colspan: 10 }, table, move));
}

// ── The dialog ──────────────────────────────────────────────────────────────

let pending = null; // { kind, scope }

const fields = {
  patient_id: el('f-id'),
  patient_name: el('f-name'),
  issuer_of_patient_id: el('f-issuer'),
  patient_birth_date: el('f-birth'),
  patient_sex: el('f-sex'),
};

function fill(p) {
  fields.patient_id.value = p.patient_id || '';
  fields.patient_name.value = (p.names && p.names[0]) || '';
  fields.issuer_of_patient_id.value = (p.issuers && p.issuers[0]) || '';
  fields.patient_birth_date.value = (p.birth_dates && p.birth_dates[0]) || '';
  const sex = (p.sexes && p.sexes[0]) || '';
  fields.patient_sex.value = ['M', 'F', 'O'].includes(sex) ? sex : '';
}

function values() {
  const out = {};
  for (const [k, input] of Object.entries(fields)) out[k] = input.value.trim();
  return out;
}

function openDialog(title, intro, kind, scope) {
  pending = { kind, scope };
  el('dialog-title').textContent = title;
  el('dialog-intro').textContent = intro;
  el('dialog-error').hidden = true;
  el('dialog-survivor').hidden = true;
  el('dialog-preview').replaceChildren(node('p', { class: 'note', text: 'Looking up the studies…' }));
  el('dialog').hidden = false;
  loadPreview();
}

function openEdit(p) {
  fill(p);
  const intro = p.inconsistent
    ? 'The studies of this patient disagree. Every study gets the values below.'
    : 'Every study of this patient gets the values below.';
  openDialog(`Edit patient ${shown(p.patient_id)}`, intro, 'correct', { patients: [p.patient_id] });
}

el('merge').addEventListener('click', () => {
  const chosen = patients.filter((p) => selected.has(p.patient_id));
  if (chosen.length < 2) return;
  fill(chosen[0]);
  openDialog(`Merge ${chosen.length} patients`,
    'All studies of the selected patients are filed under one patient.',
    'merge', { patients: chosen.map((p) => p.patient_id) });
  const box = el('survivor-choices');
  box.replaceChildren();
  chosen.forEach((p, i) => {
    const radio = node('input', { type: 'radio', name: 'survivor', onchange: () => { fill(p); renderTarget(); } });
    radio.checked = i === 0;
    box.append(node('label', { class: 'check' }, radio,
      `${shown(p.patient_id)} — ${joined(p.names)} (${p.studies} ${p.studies === 1 ? 'study' : 'studies'})`));
  });
  el('dialog-survivor').hidden = false;
});

function openMove(source, studies) {
  const others = patients.filter((p) => p.patient_id !== source.patient_id);
  fill({ patient_id: '', names: [], issuers: [], birth_dates: [], sexes: [] });
  openDialog(`Move ${studies.length} ${studies.length === 1 ? 'study' : 'studies'}`,
    `Choose the patient the studies belong to, or type the details of another one.`,
    'move', { studies });
  const box = el('survivor-choices');
  box.replaceChildren();
  const select = node('select', {
    'aria-label': 'Target patient',
    onchange: (ev) => {
      const p = others.find((o) => o.patient_id === ev.target.value);
      if (p) fill(p);
      renderTarget();
    },
  }, node('option', { value: '', text: '— type the details below —' }));
  for (const p of others) select.append(node('option', { value: p.patient_id, text: `${shown(p.patient_id)} — ${joined(p.names)}` }));
  box.append(select);
  el('dialog-survivor').hidden = false;
}

el('dialog-cancel').addEventListener('click', () => { el('dialog').hidden = true; pending = null; });
document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Escape' && !el('dialog').hidden) { el('dialog').hidden = true; pending = null; }
});
for (const input of Object.values(fields)) input.addEventListener('input', renderTarget);

let previewData = null;

async function loadPreview() {
  try {
    previewData = await api('/api/patients/preview', { method: 'POST', body: pending.scope });
    renderTarget();
  } catch (e) {
    el('dialog-preview').replaceChildren(node('p', { class: 'banner error', text: e.message }));
  }
}

/// The preview: the values found now, with instance counts, and the values
/// every instance will have.
function renderTarget() {
  if (!previewData) return;
  const v = values();
  const cols = ['patient_id', 'patient_name', 'issuer_of_patient_id', 'patient_birth_date', 'patient_sex'];
  const table = node('table', { class: 'grid' },
    node('thead', {}, node('tr', {}, node('th'), node('th', { text: 'Patient ID' }), node('th', { text: 'Name' }),
      node('th', { text: 'Issuer' }), node('th', { text: 'Birth date' }), node('th', { text: 'Sex' }),
      node('th', { class: 'num', text: 'Instances' }))));
  const body = node('tbody');
  previewData.current.forEach((row, i) => {
    body.append(node('tr', {}, node('td', { class: 'note', text: i === 0 ? 'now' : '' }),
      ...cols.map((c) => node('td', { class: row[c] === v[c] ? '' : 'changes', text: row[c] })),
      node('td', { class: 'num', text: String(row.instances) })));
  });
  body.append(node('tr', { class: 'target' }, node('td', { class: 'note', text: 'after' }),
    ...cols.map((c) => node('td', { text: v[c] })),
    node('td', { class: 'num', text: String(previewData.instances) })));
  table.append(body);
  el('dialog-preview').replaceChildren(
    node('p', { class: 'note', text: `${previewData.studies} ${previewData.studies === 1 ? 'study' : 'studies'}, ${previewData.instances} instances. Instances that already have these values are left untouched.` }),
    table);
}

el('dialog-apply').addEventListener('click', async () => {
  if (!pending) return;
  const body = { kind: pending.kind, ...pending.scope, values: values(), add_other_id: el('f-other').checked };
  try {
    const { id } = await api('/api/patients/ops', { method: 'POST', body });
    el('dialog').hidden = true;
    pending = null;
    selected.clear();
    selectedStudies.clear();
    await follow(id);
  } catch (e) {
    const err = el('dialog-error');
    err.textContent = e.message;
    err.hidden = false;
  }
});

// ── Running changes ─────────────────────────────────────────────────────────

async function follow(id) {
  el('progress').hidden = false;
  el('progress-state').textContent = 'Starting…';
  let op = null;
  for (;;) {
    try {
      op = await api(`/api/patients/ops/${id}`);
    } catch (e) {
      el('progress-state').textContent = `Cannot read the progress: ${e.message}`;
    }
    if (op) {
      const done = op.changed + op.unchanged + op.failed;
      el('progress-state').textContent = `${done} of ${op.total} instances — ${op.changed} changed${op.failed ? `, ${op.failed} failed` : ''}`;
      if (op.state !== 'running') break;
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  el('progress').hidden = true;
  if (op.state === 'done') {
    showNotice(`Done: ${op.changed} instances changed, ${op.unchanged} already had the values.`, 'ok');
  } else {
    showNotice(`${op.failed} of ${op.total} instances could not be changed — see the history to resume or undo. ${op.errors.slice(0, 3).join('; ')}`, 'error');
  }
  await Promise.all([loadPatients(), loadHistory()]);
}

// ── History ─────────────────────────────────────────────────────────────────

const KIND = { correct: 'Edit', merge: 'Merge', move: 'Move', undo: 'Undo' };

async function loadHistory() {
  try {
    const data = await api('/api/patients/ops');
    editable = data.editable;
    renderHistory(data.ops);
    applyEditable();
    const running = data.ops.find((op) => op.state === 'running');
    if (running && el('progress').hidden) follow(running.id);
  } catch (e) {
    showNotice(`Cannot read the history: ${e.message}`, 'error');
  }
}

function list(v) {
  if (Array.isArray(v)) return v.map(shown).join(', ');
  return v === null || v === undefined ? '' : shown(String(v));
}

function renderHistory(ops) {
  const body = el('history').tBodies[0];
  body.replaceChildren();
  el('history-count').textContent = ops.length ? `(${ops.length})` : '';
  if (!ops.length) {
    body.append(node('tr', { class: 'empty' }, node('td', { colspan: 9, text: 'No changes yet.' })));
    return;
  }
  for (const op of ops) {
    const s = op.summary || {};
    const inner = op.kind === 'undo' ? (s.of || {}) : s;
    let kind = KIND[op.kind] || op.kind;
    if (op.kind === 'undo') kind += ` of #${op.undoes}`;
    // An undo goes the other way: from the patient the change filed to, back.
    const from = op.kind === 'undo' ? list(inner.to) : list(inner.from);
    const to = op.kind === 'undo' ? list(inner.from) : list(inner.to);
    let state = op.state;
    if (op.undone_by) state += ` · undone by #${op.undone_by}`;
    const actions = node('td', { class: 'edit-only' });
    if (op.can_undo) {
      actions.append(node('button', { type: 'button', text: 'Undo', onclick: () => undo(op) }));
    }
    if (op.state === 'failed') {
      actions.append(node('button', { type: 'button', text: 'Resume', onclick: () => resume(op) }));
    }
    const row = node('tr', { title: op.errors.length ? op.errors.join('\n') : '' },
      node('td', { text: `#${op.id} ${new Date(op.created_at * 1000).toLocaleString()}` }),
      node('td', { text: kind }),
      node('td', { text: from }),
      node('td', { text: to }),
      node('td', { class: 'num', text: list(inner.studies) }),
      node('td', { class: 'num', text: `${op.changed} of ${op.total}${op.failed ? ` (${op.failed} failed)` : ''}` }),
      node('td', { class: op.state === 'failed' ? 'status-error' : '', text: state }),
      node('td', { text: op.requested_by }),
      actions,
    );
    body.append(row);
  }
}

async function undo(op) {
  if (!confirm(`Undo change #${op.id}? The ${op.changed} instances it changed get their previous values back.`)) return;
  try {
    const { id } = await api(`/api/patients/ops/${op.id}/undo`, { method: 'POST' });
    await follow(id);
  } catch (e) {
    showNotice(`Cannot undo #${op.id}: ${e.message}`, 'error');
  }
}

async function resume(op) {
  try {
    const { id } = await api(`/api/patients/ops/${op.id}/resume`, { method: 'POST' });
    await follow(id);
  } catch (e) {
    showNotice(`Cannot resume #${op.id}: ${e.message}`, 'error');
  }
}

// ── Sign out ────────────────────────────────────────────────────────────────

const logout = el('logout');
if (logout.dataset.user) {
  logout.hidden = false;
  logout.textContent = `Sign out ${logout.dataset.user}`;
  logout.addEventListener('click', async () => {
    await fetch('/logout', { method: 'POST', headers: { 'X-CSRF-Token': csrf } });
    location.href = '/login';
  });
}

loadPatients();
loadHistory();
