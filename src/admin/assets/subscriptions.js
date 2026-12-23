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
 *
 * The Subscriptions tab: FHIR subscriptions of the archive.
 */

import { api, clear, el, emptyRow, orDash, state } from './common.js';

// ── FHIR subscriptions ──────────────────────────────────────────────────────

export async function loadSubscriptions() {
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
