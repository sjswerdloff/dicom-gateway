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
 * The Performance tab: unusually slow operations.
 */

import { clear, el, emptyRow, orDash } from './common.js';
import {
  PERF_OP_ROWS, PERF_OUTLIERS, backendCell, fmtBytes, fmtStamp, fmtUs, isCompleted, numCell,
  outcomeCell, perf
} from './perf.js';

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

export function renderPerfOps(ops) {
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
