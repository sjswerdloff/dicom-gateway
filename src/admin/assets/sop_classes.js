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
 * The SOP Classes tab.
 */

import { api, clear, el, emptyRow, orDash, state } from './common.js';
import { numCell } from './perf.js';

// ── SOP classes ─────────────────────────────────────────────────────────────
//
// From /api/sop-classes, polled only while the tab is open, like Performance.
// Which half applies comes from the hello: learned classes and recoveries with
// a DIMSE backend retrieving by C-GET, refused and not-offered classes with a
// DIMSE frontend.

const SOP_POLL_MS = 5000;

export const sopClasses = { timer: null, loading: false };

export function setSopClassesPolling(on) {
  clearInterval(sopClasses.timer);
  sopClasses.timer = null;
  if (!on) return;
  loadSopClasses();
  sopClasses.timer = setInterval(loadSopClasses, SOP_POLL_MS);
}

export async function loadSopClasses() {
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
export function fmtDateTime(unixMs) {
  const d = new Date(unixMs);
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** A table's UID column: the UID alone, its name having a column of its own. */
function plainUidCell(uid) {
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
      tr.appendChild(plainUidCell(entry.uid));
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
      tr.appendChild(plainUidCell(r.scope_uid));
      tr.appendChild(numCell(r.missing));
      tr.appendChild(el('td', null, r.unproposed_classes.map((c) => c.name || c.uid).join(', ')));
      tr.appendChild(numCell(r.recovered));
      tr.appendChild(el('td', r.still_failed ? 'num outcome failure' : 'num', r.still_failed));
      return tr;
    });
  }

  if (frontend) {
    document.getElementById('sop-refused-count').textContent = report.refused.length;
    fillRows(document.getElementById('sop-refused'), 6, report.refused, 'none refused since start', (r) => {
      const tr = el('tr');
      tr.appendChild(el('td', null, orDash(r.peer_aet)));
      tr.appendChild(el('td', null, r.peer_addr));
      tr.appendChild(plainUidCell(r.sop_class_uid));
      tr.appendChild(sopNameCell(r.name));
      tr.appendChild(numCell(r.times));
      tr.appendChild(el('td', null, fmtDateTime(r.last_seen_unix_ms)));
      return tr;
    });

    document.getElementById('sop-not-offered-count').textContent = report.not_offered.length;
    fillRows(document.getElementById('sop-not-offered'), 5, report.not_offered, 'none since start', (r) => {
      const tr = el('tr');
      tr.appendChild(el('td', null, orDash(r.peer_aet)));
      tr.appendChild(plainUidCell(r.sop_class_uid));
      tr.appendChild(sopNameCell(r.name));
      tr.appendChild(numCell(r.instances));
      tr.appendChild(el('td', null, fmtDateTime(r.last_seen_unix_ms)));
      return tr;
    });
  }
}

export async function forgetSopClass(uid) {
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
