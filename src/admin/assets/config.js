/*
 * DICOM Gateway admin UI — the configuration form.
 *
 * The page arrives complete from the server. This runs the four things a form
 * post cannot: the connectivity probes, the path picker, signing out, and
 * waiting out the restart a save sets off.
 */

'use strict';

const formEl = document.getElementById('config-form');
const csrf = formEl ? formEl.querySelector('input[name="csrf"]').value : '';

/** Current field values, so a probe tests what is on screen, not what is on disk. */
function formBody() {
  return new URLSearchParams(new FormData(formEl));
}

// ── Connectivity probes ─────────────────────────────────────────────────────

/** What a trust just did, shown once beside the retry it set off, by probe. */
const trustNotes = {};

for (const button of document.querySelectorAll('.probe-run')) {
  button.addEventListener('click', async () => {
    const kind = button.dataset.probe;
    const out = document.querySelector(`[data-probe-result="${kind}"]`);

    button.disabled = true;
    for (const old of button.parentElement.querySelectorAll('.cert-offer, .trust-note')) old.remove();
    out.className = 'probe-result busy';
    out.textContent = 'testing…';

    try {
      const res = await fetch(`api/probe/${encodeURIComponent(kind)}`, {
        method: 'POST',
        headers: {
          'X-CSRF-Token': csrf,
          'Content-Type': 'application/x-www-form-urlencoded',
        },
        body: formBody(),
      });

      if (res.status === 401) {
        window.location.href = 'login';
        return;
      }

      const answer = await res.json();
      out.className = `probe-result ${answer.ok ? 'ok' : 'bad'}`;
      out.textContent = answer.message || answer.error || 'no answer';
      if (trustNotes[kind]) {
        const note = document.createElement('span');
        note.className = 'note trust-note';
        note.textContent = trustNotes[kind];
        out.after(note);
        delete trustNotes[kind];
      }
      if (answer.cert) button.parentElement.appendChild(certOffer(kind, answer.cert, button));
    } catch (e) {
      out.className = 'probe-result bad';
      out.textContent = String(e);
    } finally {
      button.disabled = false;
    }
  });
}

/**
 * The certificate a failed TLS probe fetched, with the button that trusts it.
 *
 * Trusting writes the chain beside the configuration and points the form's CA
 * field at it; the configuration itself only changes on Save. The server
 * fetches the chain again and refuses if it is no longer the one shown here.
 */
function certOffer(kind, cert, probeButton) {
  const box = document.createElement('div');
  box.className = 'cert-offer';

  const intro = document.createElement('p');
  intro.textContent = 'The server presents this certificate, and no CA certificate is configured to check it:';
  box.appendChild(intro);

  const rows = [
    ['Server', `${cert.host}:${cert.port}`],
    ['Subject', cert.subject],
    ['Issuer', cert.issuer],
    ['Serial', cert.serial],
    ['Valid', `${cert.not_before} – ${cert.not_after}`],
    ['Names', (cert.sans || []).join(', ')],
    ['SHA-256', cert.sha256],
  ];
  const dl = document.createElement('dl');
  for (const [label, value] of rows) {
    if (!value) continue;
    const dt = document.createElement('dt');
    dt.textContent = label;
    const dd = document.createElement('dd');
    dd.textContent = value;
    dl.append(dt, dd);
  }
  box.appendChild(dl);

  const trust = document.createElement('button');
  trust.type = 'button';
  trust.textContent = 'Trust & retry';
  const status = document.createElement('span');
  status.className = 'note';
  box.append(trust, ' ', status);

  trust.addEventListener('click', async () => {
    trust.disabled = true;
    status.textContent = 'trusting…';
    try {
      const body = formBody();
      body.set('trust_sha256', cert.sha256);
      const res = await fetch(`api/probe/${encodeURIComponent(kind)}/trust`, {
        method: 'POST',
        headers: {
          'X-CSRF-Token': csrf,
          'Content-Type': 'application/x-www-form-urlencoded',
        },
        body,
      });
      if (res.status === 401) {
        window.location.href = 'login';
        return;
      }
      const answer = await res.json();
      if (!res.ok) {
        status.textContent = answer.error || answer.message || `HTTP ${res.status}`;
        trust.disabled = false;
        return;
      }
      for (const [name, value] of answer.set) {
        const field = formEl.querySelector(`[name="${CSS.escape(name)}"]`);
        if (!field) continue;
        if (field.type === 'checkbox') field.checked = value === 'true';
        else field.value = value;
        field.dispatchEvent(new Event('change', { bubbles: true }));
      }
      trustNotes[kind] = answer.message;
      probeButton.click();
    } catch (e) {
      status.textContent = String(e);
      trust.disabled = false;
    }
  });

  return box;
}

// ── Path picker ─────────────────────────────────────────────────────────────

const picker = document.getElementById('picker');
const pickerList = document.getElementById('picker-list');
const pickerPath = document.getElementById('picker-path');
const pickerChoose = document.getElementById('picker-choose');
let pickerTarget = null;
/** 'file' picks a file; 'dir' (a Browse with data-pick="dir") picks a folder. */
let pickerMode = 'file';
/** The folder the picker shows, for "Use this folder". */
let pickerDir = '';

function closePicker() {
  picker.hidden = true;
  pickerTarget = null;
}

/** Put a chosen path into the field the picker was opened for. */
function choose(path) {
  if (!pickerTarget) return;
  pickerTarget.value = relativeTo(pickerTarget.dataset.base, path);
  pickerTarget.dispatchEvent(new Event('change', { bubbles: true }));
  closePicker();
}

pickerChoose.addEventListener('click', () => choose(pickerDir));

async function browse(dir) {
  let listing;
  try {
    const res = await fetch(`api/paths?dir=${encodeURIComponent(dir || '')}`);
    if (res.status === 401) {
      window.location.href = 'login';
      return;
    }
    listing = await res.json();
  } catch (e) {
    pickerPath.textContent = String(e);
    return;
  }

  if (listing.error) {
    pickerPath.textContent = listing.error;
    return;
  }

  pickerPath.textContent = listing.dir || 'This instance’s folders';
  pickerDir = listing.dir || '';
  // The list of roots is not a folder one could choose.
  pickerChoose.hidden = pickerMode !== 'dir' || !pickerDir;
  pickerList.replaceChildren();

  if (listing.parent) {
    pickerList.appendChild(entryRow({ name: '..', path: listing.parent, is_dir: true }));
  }
  for (const entry of listing.entries) {
    if (pickerMode === 'dir' && !entry.is_dir) continue;
    pickerList.appendChild(entryRow(entry));
  }
}

/**
 * `path` relative to `base` when it lies inside it: a pipeline's file
 * parameter names a file inside its files folder, not an absolute path.
 */
function relativeTo(base, path) {
  if (!base) return path;
  const norm = (p) => p.replace(/\\/g, '/').replace(/\/+$/, '');
  const b = norm(base);
  const p = norm(path);
  return p.toLowerCase().startsWith(`${b.toLowerCase()}/`) ? p.slice(b.length + 1) : path;
}

// A pipeline's script or files folder decides its parameter fields, so a
// change re-renders the form from the values on screen.
for (const field of document.querySelectorAll('[data-reload]')) {
  field.addEventListener('change', () => {
    const button = document.getElementById(field.dataset.reload);
    if (button && !button.disabled) button.click();
  });
}

function entryRow(entry) {
  const li = document.createElement('li');
  const button = document.createElement('button');
  button.type = 'button';
  button.className = entry.is_dir ? 'dir' : 'file';
  button.textContent = entry.is_dir ? `${entry.name}/` : entry.name;
  button.addEventListener('click', () => {
    if (entry.is_dir) {
      browse(entry.path);
    } else {
      choose(entry.path);
    }
  });
  li.appendChild(button);
  return li;
}

for (const button of document.querySelectorAll('.browse')) {
  button.addEventListener('click', () => {
    pickerTarget = document.getElementById(button.dataset.for);
    pickerMode = button.dataset.pick === 'dir' ? 'dir' : 'file';
    picker.hidden = false;
    // Start where the field already points, so an existing path opens in
    // place: the folder itself, or the folder of a file. A relative value
    // starts at the field's base (a pipeline's file parameter: its files
    // folder), or at the instance's folders.
    const current = pickerTarget.value.trim();
    const base = pickerTarget.dataset.base || '';
    const absolute = /^([a-zA-Z]:)?[\\/]/.test(current);
    let start = base;
    if (absolute) start = pickerMode === 'dir' ? current : current.replace(/[\\/][^\\/]*$/, '');
    browse(start);
  });
}

document.getElementById('picker-close').addEventListener('click', closePicker);
picker.addEventListener('click', (ev) => {
  if (ev.target === picker) closePicker();
});
document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Escape') closePicker();
});

// ── Sign out ────────────────────────────────────────────────────────────────

const logout = document.getElementById('logout');
if (logout) {
  logout.addEventListener('click', async () => {
    await fetch('logout', { method: 'POST', headers: { 'X-CSRF-Token': csrf } });
    window.location.href = 'login';
  });
}

// ── Waiting out a restart ───────────────────────────────────────────────────
//
// A save answers with a redirect, so this page is always a plain get and a
// reload can never replay the write. What the operator used to reload *for* —
// reaching a working page once the instance has come back — happens here
// instead.
//
// What it watches is `/health`, which needs no session and so can be asked
// across the restart. Not for liveness, though: the successor rebinds the port
// faster than any poll can catch, so the gap between the two processes is
// invisible and waiting for one would wait forever. It watches the run id the
// endpoint reports instead. The redirect carried the id of the process that
// wrote the file; the moment `/health` names a different one, the instance
// answering is the new one and the page can go back to it.

const RESTART = {
  /** How often to ask `/health`. */
  every: 400,
  /** The same while the old instance waits for open associations to finish. */
  everyWaiting: 2000,
  /** How long to wait for the successor before giving up and saying so. */
  budget: 120000,
};

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * The run id `/health` reports, or null while nothing is answering.
 *
 * A running instance that does not report one at all is treated as a stranger
 * rather than as the old process: better to reconnect a moment early than to
 * sit on a page whose instance is long gone.
 */
async function runningId() {
  try {
    const res = await fetch('health', { cache: 'no-store' });
    if (!res.ok) return null;
    return res.headers.get('x-instance-run') || 'unknown';
  } catch (e) {
    // Refused, reset, or unresolvable: nothing is answering yet.
    return null;
  }
}

/**
 * What the instance that wrote the file is still waiting for before it stops
 * (open DICOM associations, mostly), or null when it is not waiting. That can
 * take as long as `shutdown_wait_limit_secs`, and is no sign of trouble.
 */
async function waitingFor() {
  try {
    const res = await fetch('api/shutdown', { cache: 'no-store' });
    return res.ok ? (await res.json()).waiting_for : null;
  } catch (e) {
    return null;
  }
}

async function waitForRestart(was, tab) {
  const box = document.getElementById('restart-wait');
  const state = document.getElementById('restart-state');
  const manual = document.getElementById('restart-now');
  if (!box) return;

  // `replace`, not `assign`: going Back to the `?saved=` URL would only start
  // this wait over against an instance that is long since up.
  const target = tab ? `config?tab=${encodeURIComponent(tab)}` : 'config';
  const reconnect = () => window.location.replace(target);

  box.hidden = false;
  manual.addEventListener('click', reconnect);

  let stopped = false;
  let deadline = Date.now() + RESTART.budget;

  while (Date.now() < deadline) {
    const now = await runningId();

    if (now === null) {
      // The old process has let go of the port. Worth saying, because this is
      // the part of a restart that takes a visible moment.
      if (!stopped) {
        stopped = true;
        state.textContent = 'The instance is starting again…';
      }
    } else if (now !== was) {
      // A restart empties the in-memory session table, so this lands on the
      // sign-in page — but by way of `/config`, which remembers the tab.
      reconnect();
      return;
    } else {
      const waiting = await waitingFor();
      if (waiting) {
        // The budget is for the successor to come up, so it starts over here.
        state.textContent = `Saved. ${waiting}`;
        deadline = Date.now() + RESTART.budget;
        await sleep(RESTART.everyWaiting);
        continue;
      }
    }

    await sleep(RESTART.every);
  }

  state.textContent = 'The instance has not come back in two minutes. '
    + 'It may have refused the new configuration — check the service log.';
  manual.hidden = false;
}

const saved = new URLSearchParams(window.location.search);
if (saved.has('saved')) {
  waitForRestart(saved.get('saved'), saved.get('tab') || '');
}

// ── Tabs and relevance ──────────────────────────────────────────────────────
//
// Each tab carries the rule that decides whether its section applies, encoded
// as `select:backend.mode=0;checked:fhir.enabled`. The server has already
// applied them once, so the page arrives correct; this keeps up as the operator
// changes a mode.
//
// A tab that does not apply is disabled and explains itself through its
// tooltip, rather than disappearing — someone looking for the archive settings
// should learn they are a backend mode away, not wonder where the section went.
//
// Panels stay in the document whichever tab is open, and fields are hidden by
// the `hidden` attribute rather than disabled: a disabled control is not
// submitted, and switching modes must never discard the settings of the mode
// being left.

// Two levels of tab: the group buttons on top, the section buttons under them.
// Only the section key is state — the group follows from it, so there is one
// thing to round-trip through the form rather than two that could disagree.
const groupTabs = Array.from(document.querySelectorAll('.top-tabs [data-group]'));
const subNavs = Array.from(document.querySelectorAll('[data-group-tabs]'));
const tabs = Array.from(document.querySelectorAll('.sub-tabs [data-tab]'));
const panels = Array.from(document.querySelectorAll('[data-panel]'));
const activeTabInput = document.getElementById('active-tab');

function controlValue(name) {
  const el = formEl.elements[name];
  if (!el) return null;
  if (el.type === 'checkbox') return el.checked ? 'true' : 'false';
  return el.value;
}

function ruleHolds(encoded) {
  if (!encoded) return true;
  return encoded.split(';').every((clause) => {
    const [kind, rest] = clause.split(':');
    if (kind === 'checked') return controlValue(rest) === 'true';
    if (kind === 'select') {
      const [name, values] = rest.split('=');
      return values.split(',').includes(controlValue(name));
    }
    return true;
  });
}

function groupOf(name) {
  const tab = tabs.find((t) => t.dataset.tab === name);
  return tab ? tab.dataset.group : null;
}

function selectTab(name) {
  const group = groupOf(name);

  for (const tab of groupTabs) {
    const current = tab.dataset.group === group;
    tab.classList.toggle('current', current);
    tab.setAttribute('aria-selected', String(current));
  }
  for (const nav of subNavs) {
    nav.hidden = nav.dataset.groupTabs !== group;
  }
  for (const tab of tabs) {
    const current = tab.dataset.tab === name;
    tab.classList.toggle('current', current);
    tab.setAttribute('aria-selected', String(current));
  }
  for (const panel of panels) {
    // A class, not `hidden`: the panels share one grid cell so the area keeps
    // the height of the tallest, which taking them out of the layout would undo.
    panel.classList.toggle('open', panel.dataset.panel === name);
  }
  if (activeTabInput) activeTabInput.value = name;
}

// Open a group: its first selectable section, or its first section at all.
function selectGroup(group) {
  const inGroup = tabs.filter((t) => t.dataset.group === group);
  const target = inGroup.find((t) => !t.disabled) || inGroup[0];
  if (target) selectTab(target.dataset.tab);
}

function currentTab() {
  const tab = tabs.find((t) => t.classList.contains('current'));
  return tab ? tab.dataset.tab : null;
}

function applyRelevance() {
  // Fields first: a tab's own controls decide what the rest of the form shows.
  for (const el of formEl.querySelectorAll('.field[data-when]')) {
    el.hidden = !ruleHolds(el.dataset.when);
  }

  for (const tab of tabs) {
    if (!('when' in tab.dataset)) continue;
    const applies = ruleHolds(tab.dataset.when);
    tab.disabled = !applies;
    if (!applies && tab.dataset.reason) {
      tab.title = tab.dataset.reason;
    } else {
      tab.removeAttribute('title');
    }
  }

  // A group is dead only when everything inside it is.
  for (const tab of groupTabs) {
    const inGroup = tabs.filter((t) => t.dataset.group === tab.dataset.group);
    tab.disabled = inGroup.length > 0 && inGroup.every((t) => t.disabled);
  }

  // The open tab may have just become unavailable — a mode change can do that.
  // Stay in the same group if anything there is still selectable: a backend
  // mode change should not throw the operator back to the frontend.
  const open = tabs.find((t) => t.dataset.tab === currentTab());
  if (!open || open.disabled) {
    const sameGroup = open
      && tabs.find((t) => t.dataset.group === open.dataset.group && !t.disabled);
    const fallback = sameGroup || tabs.find((t) => !t.disabled);
    if (fallback) selectTab(fallback.dataset.tab);
  }
}

for (const tab of tabs) {
  tab.addEventListener('click', () => {
    if (!tab.disabled) selectTab(tab.dataset.tab);
  });
}

for (const tab of groupTabs) {
  tab.addEventListener('click', () => {
    if (!tab.disabled) selectGroup(tab.dataset.group);
  });
}

if (formEl) {
  formEl.addEventListener('change', applyRelevance);
  applyRelevance();
}
