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
// The Clients page: reading a CSR file into its text area, asking before a
// revocation, and waiting out the restart a save sets off. The page works
// without it — a CSR can be pasted, and a reload finds the restarted instance.

const csrfEl = document.getElementById('csrf');
const csrf = csrfEl ? csrfEl.value : '';

// ── CSR files ───────────────────────────────────────────────────────────────
//
// Read in the browser and put into the text area, so the form stays a plain
// urlencoded post and the server never handles an upload.

for (const input of document.querySelectorAll('input.csr-file')) {
  input.addEventListener('change', async () => {
    const file = input.files && input.files[0];
    const target = document.getElementById(input.dataset.for);
    if (!file || !target) return;
    target.value = await file.text();
  });
}

// The CSR text area and file picker only apply to "Sign the client's CSR".
// Disabled here rather than in the markup, so that a CSR can still be pasted
// with scripts off. A form the server rendered disabled stays disabled.
for (const select of document.querySelectorAll('select[name="key"]')) {
  const field = select.closest('form').querySelector('.csr-field');
  if (!field || select.disabled) continue;
  const sync = () => {
    const on = select.value === 'csr';
    for (const el of field.querySelectorAll('textarea, input')) el.disabled = !on;
    field.classList.toggle('inactive', !on);
  };
  select.addEventListener('change', sync);
  sync();
}

// ── Help ────────────────────────────────────────────────────────────────────
//
// The ☰ menu is a <details> element, so it opens without script. This adds the
// "?" links beside the headings, which open it at their section, a close
// button, and Escape.

const helpMenu = document.querySelector('details.help-menu');
if (helpMenu) {
  const showHelp = (id) => {
    helpMenu.open = true;
    const section = document.getElementById(id);
    if (!section) return;
    section.scrollIntoView({ block: 'start' });
    section.classList.remove('flash');
    void section.offsetWidth; // restart the animation
    section.classList.add('flash');
  };
  // Every link to a help section: the "?"s and the panel's own contents list.
  for (const link of document.querySelectorAll('a[href^="#help-"]')) {
    link.addEventListener('click', (event) => {
      event.preventDefault();
      showHelp(link.getAttribute('href').slice(1));
    });
  }
  const close = helpMenu.querySelector('.help-close');
  if (close) close.addEventListener('click', () => { helpMenu.open = false; });
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && helpMenu.open) helpMenu.open = false;
  });
}

// ── Confirmation ────────────────────────────────────────────────────────────

for (const button of document.querySelectorAll('button[data-confirm]')) {
  button.addEventListener('click', (event) => {
    if (!window.confirm(button.dataset.confirm)) event.preventDefault();
  });
}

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
// As on the configuration page: `/health` reports an id per run of the
// process, and the save carried the id of the one that wrote the file. A
// different id means the successor is answering.

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function runningId() {
  try {
    const res = await fetch('health', { cache: 'no-store' });
    if (!res.ok) return null;
    return res.headers.get('x-instance-run') || 'unknown';
  } catch (e) {
    return null;
  }
}

/** What the old instance still waits for before it stops, or null; see config.js. */
async function waitingFor() {
  try {
    const res = await fetch('api/shutdown', { cache: 'no-store' });
    return res.ok ? (await res.json()).waiting_for : null;
  } catch (e) {
    return null;
  }
}

/**
 * Resolve once an instance other than `was` answers, or two minutes after the
 * old one last said it was waiting. `say` shows what is happening meanwhile.
 */
async function restarted(was, say) {
  let deadline = Date.now() + 120000;
  let stopped = false;
  while (Date.now() < deadline) {
    const now = await runningId();
    if (now === null && !stopped) {
      stopped = true;
      say('The instance is starting again…');
    } else if (now !== null && now !== was) {
      return true;
    } else if (now === was) {
      const waiting = await waitingFor();
      if (waiting) {
        say(`Saved. ${waiting}`);
        deadline = Date.now() + 120000;
        await sleep(2000);
        continue;
      }
    }
    await sleep(400);
  }
  return false;
}

const params = new URLSearchParams(window.location.search);
if (params.has('saved')) {
  // After a change that issued nothing: wait, then come back to the list.
  const box = document.getElementById('restart-wait');
  const state = document.getElementById('restart-state');
  const manual = document.getElementById('restart-now');
  if (box) {
    box.hidden = false;
    const reconnect = () => window.location.replace('clients');
    manual.addEventListener('click', reconnect);
    restarted(params.get('saved'), (text) => {
      state.textContent = text;
    }).then((back) => {
      if (back) {
        reconnect();
      } else {
        state.textContent = 'The instance has not come back in two minutes. '
          + 'It may have refused the new configuration — check the service log.';
        manual.hidden = false;
      }
    });
  }
}

// After issuing: never navigate away — the bundle on this page is the only
// copy. Only say when the instance is back.
const issued = document.getElementById('issued-restart');
if (issued) {
  restarted(issued.dataset.was, (text) => {
    issued.textContent = text;
  }).then((back) => {
    issued.textContent = back
      ? 'The instance has restarted with the change. Download the bundle before you leave this page.'
      : 'The instance has not come back in two minutes — check the service log. The configuration is saved; the bundle works once the instance runs with it.';
  });
}
