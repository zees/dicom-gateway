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
    // Choosing a CSR file means signing it: select that option too.
    const select = input.closest('form').querySelector('select[name="key"]');
    if (select) select.value = 'csr';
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
    await fetch('/logout', { method: 'POST', headers: { 'X-CSRF-Token': csrf } });
    window.location.href = '/login';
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
    const res = await fetch('/health', { cache: 'no-store' });
    if (!res.ok) return null;
    return res.headers.get('x-instance-run') || 'unknown';
  } catch (e) {
    return null;
  }
}

/** Resolve once an instance other than `was` answers, or after two minutes. */
async function restarted(was, onStopped) {
  const deadline = Date.now() + 120000;
  let stopped = false;
  while (Date.now() < deadline) {
    const now = await runningId();
    if (now === null && !stopped) {
      stopped = true;
      onStopped();
    } else if (now !== null && now !== was) {
      return true;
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
    const reconnect = () => window.location.replace('/clients');
    manual.addEventListener('click', reconnect);
    restarted(params.get('saved'), () => {
      state.textContent = 'The instance is starting again…';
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
  restarted(issued.dataset.was, () => {
    issued.textContent = 'The instance is restarting to apply the change…';
  }).then((back) => {
    issued.textContent = back
      ? 'The instance has restarted with the change. Download the bundle before you leave this page.'
      : 'The instance has not come back in two minutes — check the service log. The configuration is saved; the bundle works once the instance runs with it.';
  });
}
