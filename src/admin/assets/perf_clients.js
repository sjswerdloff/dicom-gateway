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
 * The Performance tab: the clients table and selecting clients.
 */

import { api, clear, el, emptyRow, fmtDuration } from './common.js';
import {
  CLIENT_ROLES, CLIENT_SLOTS, PERF_CHART_MODE_KEY, backendCell, clientClass, fmtBytes, fmtRate,
  fmtUs, loadPerf, numCell, perf, protocolLabel, renderPerf, saveClientSelection,
  saveHiddenKinds
} from './perf.js';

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

export function opCount(stats) {
  return stats.ok + stats.warnings + stats.failed + stats.aborted;
}

export function renderClients(report, windowKey, shown) {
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

export function setClientSelected(id, on) {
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
export function selectOnlyClient(id) {
  perf.selected = [id];
  perf.clientSlots = new Map();
  assignClientSlots();
  setChartMode('combined');
  clientSelectionChanged();
}

export function clearClientSelection() {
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

export function setChartMode(mode) {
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
export function renderOpFilterMenu(kinds) {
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

export function setKindsHidden(kinds, hidden) {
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

export async function setKindRecorded(box) {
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

export function renderPerfSummary(rows, windowKey) {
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
export function renderAssocSummary(inbound, outbound, dimseShown) {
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
export function retrieveCacheStatus(cache) {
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
export function renderRequestSummary(summary, windowKey) {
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
export const ASSOC_PURPOSE = {
  backend: ['backend', 'opened by the DIMSE backend to serve an operation'],
  destination: ['destination', 'opened by the gateway to a move or SEND-RS destination'],
};

/**
 * Inbound: a peer opened it. Outbound: the gateway opened it, either to reach
 * its backend or to deliver to a destination — told apart by `purpose`.
 */
export function directionCell(direction, purpose) {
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
