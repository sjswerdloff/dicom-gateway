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
 * The Associations tab: DIMSE associations and DICOMweb/FHIR requests, with their
 * detail dialogs.
 */

import { api, clear, el, emptyRow, orDash } from './common.js';
import {
  MAX_PERF_ASSOCS, fmtBytes, fmtStamp, fmtUs, numCell, outcomeLabel, perf
} from './perf.js';
import { ASSOC_PURPOSE, directionCell } from './perf_clients.js';

// ── Associations ────────────────────────────────────────────────────────────

//
// Two sources, joined by association id: the live feed's inbound associations
// (open, and closed within 5 minutes, with the operation they carried), and
// the performance recorder's closed ones in both directions (with setup,
// counts and outcome, the last 500 kept). The recorder's rows come from
// /api/perf, polled while this tab is open as while the Performance tab is.

// The live feed lists closed associations for this long.
const RECENT_ASSOC_MS = 5 * 60 * 1000;

export const assocLive = { open: [], closed: [] };

export function panelShown(name) {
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

export function renderAssocs() {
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
export async function showAssocDetail(id) {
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
export function resetDetailModal(title, wide) {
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

export const httpRequests = { timer: null, loading: false };

/** Only a gateway with a DICOMweb frontend has requests to list. */
function httpRequestsShown() {
  return !document.getElementById('http-requests').hidden;
}

export function setHttpRequestsPolling(on) {
  clearInterval(httpRequests.timer);
  httpRequests.timer = null;
  if (!on) return;
  loadHttpRequests();
  httpRequests.timer = setInterval(loadHttpRequests, HTTP_POLL_MS);
}

export async function loadHttpRequests() {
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
export async function showHttpRequestDetail(id) {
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
