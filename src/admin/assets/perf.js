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
 * The Performance tab: polling, the operations table, the summary and the detail of
 * one operation.
 */

import { api, el, fmtDuration, fmtTime } from './common.js';
import { panelShown, renderAssocs } from './assocs.js';
import {
  renderAssocSummary, renderClients, renderOpFilterMenu, renderPerfSummary,
  renderRequestSummary, retrieveCacheStatus
} from './perf_clients.js';
import { renderPerfOps } from './perf_slow.js';
import { hidePerfTooltip, renderPerfCharts } from './perf_chart.js';

// ── Performance ─────────────────────────────────────────────────────────────
//
// Timings come from /api/perf, polled only while the tab is open. The gateway
// keeps them whether or not anyone is watching, so opening the tab late loses
// nothing, and a page left on another tab costs the gateway nothing extra.

const PERF_POLL_MS = 2000;
export const MAX_PERF_ASSOCS = 500;
// Rows drawn into the table; the chart plots everything held.
export const PERF_OP_ROWS = 200;
// The operations table, until "show all": the newest that did not complete and
// the most unusually slow completed ones, this many of each.
export const PERF_OUTLIERS = 10;
export const SVG_NS = 'http://www.w3.org/2000/svg';

// Clients on one chart get a colour of their own from these many slots: the
// categorical colours that stay apart pairwise in a scatter plot, also under
// colour-vision deficiency. Further selected clients share a neutral one.
export const CLIENT_SLOTS = 3;
// A plot with more dots than half its width in pixels turns into a band per
// interval, with only the slow and the failed operations as dots.
export const DENSE_DOTS_PER_PX = 0.5;
// Width of one interval of the band, and the operations it needs for one.
export const BAND_PX = 14;
export const BAND_MIN_OPS = 5;
export const PANEL_MIN_WIDTH = 320;

export const CLIENT_ROLES = {
  ae: ['AE title', 'A DIMSE requester, by its calling AE title'],
  ip: ['address', 'An HTTP requester, by its IP address'],
  destination: ['SEND-RS', 'A SEND-RS destination the gateway sent to'],
};

// Fixed order: a protocol keeps its colour whatever the filter shows.
export const PROTOCOLS = [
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

export function saveHiddenKinds() {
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
export const PERF_CHART_MODE_KEY = 'dicom-gateway.perf-chart-mode';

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

export function saveClientSelection() {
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
export const PERF_PHASES_KEY = 'dicom-gateway.perf-summary-phases';
const PERF_SECTIONS_KEY = 'dicom-gateway.perf-open-sections';

export function loadStoredJson(key, fallback) {
  try {
    const value = JSON.parse(localStorage.getItem(key));
    return value === null ? fallback : value;
  } catch (_) {
    return fallback;
  }
}

export function storeJson(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch (_) {
    // Storage blocked: the choice simply does not survive a reload.
  }
}

export function setSummaryPhases(on) {
  document.getElementById('perf-summary-phases').checked = on;
  document.getElementById('perf-summary').classList.toggle('show-phases', on);
}

/** Restores the open sections, and remembers them as they are toggled. */
export function initPerfSections() {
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

export const perf = {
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

export function protocolLabel(id) {
  const entry = PROTOCOLS.find((p) => p.id === id);
  return entry ? entry.label : id;
}

export function outcomeLabel(outcome) {
  return OUTCOME_LABELS[outcome] || outcome;
}

export function isCompleted(op) {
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
export function fmtStamp(unixMs) {
  return sameDay(new Date(unixMs), new Date()) ? fmtTime(unixMs) : `${fmtDay(unixMs)} ${fmtTime(unixMs)}`;
}

/** A time-axis label: `14:05:09`, or `09-29 14:05` on an axis that spans days. */
export function fmtAxisTime(ms, domain) {
  return sameDay(new Date(domain.start), new Date(domain.end))
    ? fmtTime(ms).slice(0, 8)
    : `${fmtDay(ms)} ${fmtTime(ms).slice(0, 5)}`;
}

export function clientLabel(id) {
  const client = perf.clientById.get(id);
  return client ? client.label : id.slice(id.indexOf(':') + 1);
}

/** The colour class of a client on the one chart. */
export function clientClass(id) {
  const slot = perf.clientSlots.get(id);
  return slot === undefined ? 'client-other' : `client-${slot}`;
}

/** Microseconds, in whichever unit keeps the number short. */
export function fmtUs(us) {
  if (us === null || us === undefined) return '—';
  if (us < 1000) return `${us} µs`;
  if (us < 10000) return `${(us / 1000).toFixed(2)} ms`;
  if (us < 1e6) return `${(us / 1000).toFixed(us < 100000 ? 1 : 0)} ms`;
  if (us < 60e6) return `${(us / 1e6).toFixed(2)} s`;
  return fmtDuration(us / 1e6);
}

/** A decade on the chart's axis: 100 µs, 1 ms, 10 s. */
export function fmtDecade(us) {
  if (us < 1000) return `${us} µs`;
  if (us < 1e6) return `${us / 1000} ms`;
  return `${us / 1e6} s`;
}

export function fmtBytes(n) {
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
export function fmtRate(amount, busyUs, unit) {
  if (!amount || !busyUs) return '—';
  const rate = amount / unit / (busyUs / 1e6);
  if (rate >= 100) return rate.toFixed(0);
  return rate.toFixed(rate >= 10 ? 1 : 2);
}

export function statusText(op) {
  if (op.status === null || op.status === undefined) return null;
  return op.protocol === 'dimse'
    ? `0x${op.status.toString(16).toUpperCase().padStart(4, '0')}`
    : String(op.status);
}

export function numCell(text) {
  return el('td', 'num', text);
}

// The DICOMweb backend's phases, in the order a request meets them: field,
// short name for the table split, name in the breakdown, and what a large one
// means.
export const DICOMWEB_PHASES = [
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
export const DIMSE_PHASES = [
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
export function backendCell(us, archive, dicomweb, dimse) {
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

export function outcomeCell(outcome) {
  return el('td', `outcome ${outcome}`, outcomeLabel(outcome));
}

export function setPerfPolling(on) {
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
export async function loadPerf(again = false) {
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

export function renderPerf() {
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
