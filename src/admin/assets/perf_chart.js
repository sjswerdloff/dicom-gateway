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
 * The Performance tab: the chart and its small multiples.
 */

import { api, clear, el, orDash } from './common.js';
import { resetDetailModal } from './assocs.js';
import {
  BAND_MIN_OPS, BAND_PX, CLIENT_ROLES, DENSE_DOTS_PER_PX, DICOMWEB_PHASES, DIMSE_PHASES,
  PANEL_MIN_WIDTH, PROTOCOLS, SVG_NS, clientClass, clientLabel, fmtAxisTime, fmtBytes,
  fmtDecade, fmtRate, fmtStamp, fmtUs, isCompleted, loadPerf, outcomeLabel, perf,
  protocolLabel, statusText
} from './perf.js';
import { opCount } from './perf_clients.js';

// ── Performance chart ───────────────────────────────────────────────────────
//
// One dot per operation: when it finished on x, its total latency on a log
// scale on y — a C-ECHO and a study retrieve differ by five orders of
// magnitude. Colour is the frontend protocol, or the client when two or more
// are selected; an operation that did not complete is drawn hollow, so the
// distinction never rests on colour alone.
//
// Where dots would pile up, each interval shows a band instead — median line,
// p50–p95 shading — and only the operations slower than their interval's p95
// and the failed ones stay dots. Either as one chart, or one small chart per
// client on shared axes.

function svgEl(tag, attrs, className) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [name, value] of Object.entries(attrs)) node.setAttribute(name, value);
  if (className) node.setAttribute('class', className);
  return node;
}

function legendItem(dotClass, text) {
  const item = el('span', 'legend-item');
  item.append(el('span', dotClass), el('span', null, text));
  return item;
}

function opEnd(op) {
  return op.unix_ms + op.total_us / 1000;
}

/** Time and latency ranges covering `ops`, shared by every plot drawn from them. */
function chartDomain(ops) {
  const now = perf.report.now_unix_ms;
  let start = now - 60000; // at least a minute, so a single burst is not stretched edge to edge
  let end = now;
  let min = Infinity;
  let max = 1;
  for (const op of ops) {
    const e = opEnd(op);
    start = Math.min(start, e);
    end = Math.max(end, e);
    min = Math.min(min, Math.max(op.total_us, 1));
    max = Math.max(max, op.total_us);
  }
  const lo = Math.floor(Math.log10(Number.isFinite(min) ? min : 1));
  const hi = Math.max(lo + 1, Math.ceil(Math.log10(max)));
  return { start, end, lo, hi };
}

/** The nearest rank `q` of sorted `values`. */
function rank(values, q) {
  return values[Math.min(values.length - 1, Math.max(0, Math.ceil(q * values.length) - 1))];
}

/**
 * Median and p95 of the completed operations per interval, and which
 * operations stay dots: the failed ones, those slower than their interval's
 * p95, and all of an interval too thin for a band.
 */
function latencyBands(ops, domain, plotW) {
  const count = Math.max(8, Math.round(plotW / BAND_PX));
  const span = domain.end - domain.start;
  const bucketOf = (op) => Math.min(count - 1, Math.floor(((opEnd(op) - domain.start) / span) * count));
  const totals = Array.from({ length: count }, () => []);
  for (const op of ops) if (isCompleted(op)) totals[bucketOf(op)].push(op.total_us);

  const bands = new Array(count).fill(null);
  totals.forEach((values, i) => {
    if (values.length < BAND_MIN_OPS) return;
    values.sort((a, b) => a - b);
    bands[i] = { p50: rank(values, 0.5), p95: rank(values, 0.95) };
  });
  const dot = ops.map((op) => {
    const band = bands[bucketOf(op)];
    return !isCompleted(op) || !band || op.total_us > band.p95;
  });
  return { count, bands, dot };
}

/** Each unbroken run of intervals as a step-shaped band with its median. */
function drawBands(svg, { count, bands }, domain, x, y) {
  const edge = (i) => x(domain.start + ((domain.end - domain.start) * i) / count);
  let run = [];
  const flush = () => {
    if (!run.length) return;
    const top = run.flatMap((i) => [[edge(i), y(bands[i].p95)], [edge(i + 1), y(bands[i].p95)]]);
    const mid = run.flatMap((i) => [[edge(i), y(bands[i].p50)], [edge(i + 1), y(bands[i].p50)]]);
    const shape = [...top, ...mid.slice().reverse()].map(([px, py]) => `${px},${py}`).join(' ');
    svg.appendChild(svgEl('polygon', { points: shape }, 'chart-band'));
    svg.appendChild(svgEl('polyline', { points: mid.map(([px, py]) => `${px},${py}`).join(' ') }, 'chart-median'));
    run = [];
  };
  for (let i = 0; i < count; i += 1) {
    if (bands[i]) run.push(i);
    else flush();
  }
  flush();
}

/**
 * Axes and dots of `ops` into `svg`, laid out `width` wide on `domain`.
 * Returns the dots drawn, for hover and click, and whether it drew bands.
 */
function drawScatter(svg, ops, domain, { width, height, m, xTicks, colourOf, empty }) {
  svg.setAttribute('viewBox', `0 0 ${width} ${height}`);
  svg.setAttribute('width', width);
  svg.setAttribute('height', height);
  svg.replaceChildren();

  const plotW = Math.max(1, width - m.left - m.right);
  const plotH = height - m.top - m.bottom;
  const { start, end, lo, hi } = domain;
  const x = (ms) => m.left + ((ms - start) / (end - start)) * plotW;
  const y = (us) => m.top + plotH - ((Math.log10(Math.max(us, 1)) - lo) / (hi - lo)) * plotH;

  for (let decade = lo; decade <= hi; decade += 1) {
    const yy = y(10 ** decade);
    svg.appendChild(svgEl('line', { x1: m.left, x2: width - m.right, y1: yy, y2: yy },
      decade === lo ? 'chart-axis' : 'chart-grid'));
    const label = svgEl('text', { x: m.left - 8, y: yy + 4, 'text-anchor': 'end' }, 'chart-tick');
    label.textContent = fmtDecade(10 ** decade);
    svg.appendChild(label);
  }
  for (let i = 0; i <= xTicks; i += 1) {
    const ms = start + ((end - start) * i) / xTicks;
    const anchor = i === 0 ? 'start' : i === xTicks ? 'end' : 'middle';
    const label = svgEl('text', { x: x(ms), y: height - 8, 'text-anchor': anchor }, 'chart-tick');
    label.textContent = fmtAxisTime(ms, domain);
    svg.appendChild(label);
  }

  if (!ops.length) {
    const note = svgEl('text', { x: m.left + plotW / 2, y: m.top + plotH / 2, 'text-anchor': 'middle' }, 'chart-empty');
    note.textContent = empty;
    svg.appendChild(note);
    return { points: [], dense: false };
  }

  const dense = ops.length > plotW * DENSE_DOTS_PER_PX;
  let drawn = null;
  if (dense) {
    const bands = latencyBands(ops, domain, plotW);
    drawBands(svg, bands, domain, x, y);
    drawn = bands.dot;
  }

  // Completed operations first, so a failure is never buried under them.
  const order = ops.map((_, i) => i)
    .filter((i) => !drawn || drawn[i])
    .sort((a, b) => Number(!isCompleted(ops[a])) - Number(!isCompleted(ops[b])));
  const points = [];
  for (const i of order) {
    const op = ops[i];
    const end = opEnd(op);
    const cx = x(end);
    const cy = y(op.total_us);
    const dot = svgEl('circle', { cx, cy, r: 4 },
      `chart-dot ${colourOf(op)}${isCompleted(op) ? '' : ' hollow'}`);
    svg.appendChild(dot);
    points.push({ cx, cy, op, dot, end });
  }
  return { points, dense };
}

/**
 * The key: protocols, or the selected clients when they are the colours;
 * hollow for failures; the band when one is drawn.
 */
function renderPerfLegend(ops, byClient, dense) {
  const legend = document.getElementById('perf-legend');
  clear(legend);
  if (byClient) {
    for (const id of perf.selected) {
      if (perf.clientSlots.has(id)) legend.appendChild(legendItem(`legend-dot ${clientClass(id)}`, clientLabel(id)));
    }
    const others = perf.selected.filter((id) => !perf.clientSlots.has(id)).length;
    if (others) {
      legend.appendChild(legendItem('legend-dot client-other',
        `${others} more selected ${others === 1 ? 'client' : 'clients'}`));
    }
  } else {
    const present = PROTOCOLS.filter((p) => ops.some((op) => op.protocol === p.id));
    // A single protocol is named by the filter; a key earns its place at two.
    if (present.length > 1) {
      for (const p of present) legend.appendChild(legendItem(`legend-dot ${p.id}`, p.label));
    }
  }
  if (ops.some((op) => !isCompleted(op))) {
    legend.appendChild(legendItem('legend-dot hollow', 'failed or aborted'));
  }
  if (dense) {
    legend.appendChild(legendItem('legend-band',
      'median and p50–p95 per interval; slower operations and failures as dots'));
  }
}

export function renderPerfCharts(ops) {
  hidePerfTooltip();
  perf.chartPoints = new Map();
  const multiples = perf.chartMode === 'clients';
  document.getElementById('perf-chart').hidden = multiples;
  document.getElementById('perf-multiples').hidden = !multiples;
  if (multiples) renderPerfMultiples(ops);
  else renderPerfChart(ops);
}

function renderPerfChart(ops) {
  const container = document.getElementById('perf-chart');
  const svg = document.getElementById('perf-svg');
  const width = container.clientWidth;
  // A hidden tab measures as zero; the tab redraws on its next poll.
  if (!width || !perf.report) return;

  // A colour per client once there are two to tell apart.
  const byClient = perf.selected.length > 1;
  const { points, dense } = drawScatter(svg, ops, chartDomain(ops), {
    width,
    height: 260,
    m: { top: 12, right: 16, bottom: 28, left: 64 },
    xTicks: 4,
    colourOf: byClient ? (op) => clientClass(op.client) : (op) => op.protocol,
    empty: 'no operations to plot',
  });
  perf.chartPoints.set(svg, points);
  renderPerfLegend(ops, byClient, dense);
}

/**
 * One small chart per client, on the same time and latency axes so they
 * compare at a glance: the selected clients, or every client shown.
 */
function renderPerfMultiples(ops) {
  const grid = document.getElementById('perf-multiples-grid');
  const width = grid.clientWidth;
  if (!width || !perf.report) return;

  const byClient = new Map();
  for (const op of ops) {
    if (!byClient.has(op.client)) byClient.set(op.client, []);
    byClient.get(op.client).push(op);
  }
  const protocol = document.getElementById('perf-protocol').value;
  const recent = (id) => {
    const client = perf.clientById.get(id);
    return client ? opCount(client.recent) : 0;
  };
  const ids = perf.selected.length
    ? perf.selected.filter((id) => perf.clientById.has(id))
    : perf.report.clients
      .filter((c) => protocol === 'all' || c.protocols.includes(protocol))
      .sort((a, b) => recent(b.id) - recent(a.id) || b.last_unix_ms - a.last_unix_ms)
      .map((c) => c.id);

  clear(grid);
  if (!ids.length) {
    grid.appendChild(el('p', 'perf-note', 'no clients to plot'));
    renderPerfLegend(ops, false, false);
    return;
  }

  const gap = 12;
  const columns = Math.max(1, Math.floor((width + gap) / (PANEL_MIN_WIDTH + gap)));
  grid.style.gridTemplateColumns = `repeat(${columns}, minmax(0, 1fr))`;
  // Less the panel's 1 px border on either side.
  const panelWidth = Math.floor((width - gap * (columns - 1)) / columns) - 2;
  const domain = chartDomain(ops);
  let dense = false;
  for (const id of ids) {
    const client = perf.clientById.get(id);
    const own = byClient.get(id) || [];
    const panel = el('div', 'perf-panel');
    const title = el('button', 'perf-panel-title');
    title.type = 'button';
    title.dataset.client = id;
    title.title = 'Show only this client, on one chart';
    title.appendChild(el('span', 'perf-panel-name', client.label));
    const role = CLIENT_ROLES[client.role] ? CLIENT_ROLES[client.role][0] : client.role;
    title.appendChild(el('span', 'perf-panel-meta',
      `${role} · ${own.length} ${own.length === 1 ? 'operation' : 'operations'}`));
    const svg = svgEl('svg', { role: 'img', 'aria-label': `Total latency of ${client.label}'s operations over time` });
    panel.append(title, svg);
    grid.appendChild(panel);

    const drawnPanel = drawScatter(svg, own, domain, {
      width: panelWidth,
      height: 150,
      m: { top: 8, right: 10, bottom: 24, left: 56 },
      xTicks: 2,
      colourOf: (op) => op.protocol,
      empty: 'no operations shown',
    });
    perf.chartPoints.set(svg, drawnPanel.points);
    dense = dense || drawnPanel.dense;
  }
  renderPerfLegend(ops, false, dense);
}

/** The plot under the pointer and its dot nearest to it, if within reach. */
export function nearestPoint(ev) {
  const svg = ev.target.closest ? ev.target.closest('svg') : null;
  const points = svg ? perf.chartPoints.get(svg) : null;
  if (!points) return null;
  const rect = svg.getBoundingClientRect();
  const px = ev.clientX - rect.left;
  const py = ev.clientY - rect.top;
  // Near is enough: nobody reliably lands on an 8 px dot.
  let best = null;
  let bestDistance = 24 * 24;
  for (const point of points) {
    const d = (point.cx - px) ** 2 + (point.cy - py) ** 2;
    if (d <= bestDistance) {
      best = point;
      bestDistance = d;
    }
  }
  return best && { ...best, svg };
}

export function perfHover(ev) {
  const box = ev.currentTarget;
  const point = nearestPoint(ev);
  if (perf.active && (!point || perf.active.dot !== point.dot)) perf.active.dot.classList.remove('active');
  perf.active = point;

  const tip = box.querySelector('.perf-tooltip');
  if (!point) {
    tip.hidden = true;
    return;
  }
  point.dot.classList.add('active');

  const { op } = point;
  clear(tip);
  tip.appendChild(el('strong', null, fmtUs(op.total_us)));
  tip.appendChild(el('div', null, `${op.label} · ${protocolLabel(op.protocol)}`));
  if (op.sop_classes.length === 1) {
    tip.appendChild(el('div', 'muted', op.sop_classes[0].name || op.sop_classes[0].uid));
  } else if (op.sop_classes.length > 1) {
    tip.appendChild(el('div', 'muted', `${op.sop_classes.length} SOP classes`));
  }
  tip.appendChild(el('div', 'muted', `${orDash(op.peer)} · ${fmtStamp(point.end)}`));
  if (op.outcome !== 'success') {
    tip.appendChild(el('div', `outcome ${op.outcome}`, outcomeLabel(op.outcome)));
  }
  tip.hidden = false;

  // The dot's place in the box the tooltip is positioned in.
  const boxRect = box.getBoundingClientRect();
  const svgRect = point.svg.getBoundingClientRect();
  const cx = point.cx + svgRect.left - boxRect.left;
  const cy = point.cy + svgRect.top - boxRect.top;
  const right = cx + 14;
  const left = right + tip.offsetWidth > box.clientWidth ? cx - 14 - tip.offsetWidth : right;
  tip.style.left = `${Math.max(0, left)}px`;
  tip.style.top = `${Math.max(0, cy - tip.offsetHeight / 2)}px`;
}

export function hidePerfTooltip() {
  if (perf.active) perf.active.dot.classList.remove('active');
  perf.active = null;
  for (const tip of document.querySelectorAll('.perf-tooltip')) tip.hidden = true;
}

export function showPerfDetail(seq) {
  const op = perf.ops.find((o) => o.seq === seq);
  if (!op) return;

  const fields = resetDetailModal(`${op.label} · ${fmtUs(op.total_us)}`, op.request_rows > 0);

  const status = statusText(op);
  const rows = [
    ['Started', new Date(op.unix_ms).toLocaleString()],
    ['Protocol', protocolLabel(op.protocol)],
    ['Backend', op.via],
    [op.kind === 'send_rs' ? 'Destination' : 'Peer', orDash(op.peer)],
    ['Client', clientLabel(op.client)],
    ['Association', op.assoc_id === null ? '—' : op.assoc_id],
    ['Outcome', status ? `${outcomeLabel(op.outcome)} (status ${status})` : outcomeLabel(op.outcome)],
  ];

  // What it was about — only what the operation named or moved, so a study
  // retrieve shows its study and its SOP classes but no single instance.
  if (op.study_uid) rows.push(['Study UID', op.study_uid]);
  if (op.series_uid) rows.push(['Series UID', op.series_uid]);
  if (op.sop_instance_uid) rows.push(['SOP instance', op.sop_instance_uid]);
  if (op.sop_classes.length) {
    rows.push([op.sop_classes.length === 1 ? 'SOP class' : 'SOP classes', sopClassLines(op.sop_classes)]);
  }

  // Size per instance is what tells a heavy RT Dose from a light RT Plan.
  const perInstance = op.sop_classes.length && op.instances > 1 && op.bytes
    ? ` · ${fmtBytes(op.bytes / op.instances)} per instance`
    : '';
  rows.push(
    ['First result after', fmtUs(op.first_us)],
    ['Instances', op.instances || '—'],
    ['Size', `${fmtBytes(op.bytes)}${perInstance}`],
  );

  const dw = op.dicomweb;
  if (dw) {
    const retries = dw.retries ? ` · ${dw.retries} ${dw.retries === 1 ? 'retry' : 'retries'}` : '';
    rows.push(['Backend requests', `${dw.requests}${retries}`]);
    if (dw.bytes_in) rows.push(['Downloaded', transferText(dw.bytes_in, dw.download_us, 'while downloading')]);
    if (dw.bytes_out) rows.push(['Uploaded', transferText(dw.bytes_out, dw.upload_us, 'while uploading')]);
  }
  const dim = op.dimse;
  if (dim) {
    rows.push(['Backend requests',
      `${dim.associations} ${dim.associations === 1 ? 'association' : 'associations'}`]);
    if (dim.bytes_in) rows.push(['Received', transferText(dim.bytes_in, dim.stream_us, 'while streaming')]);
    if (dim.bytes_out) rows.push(['Sent', transferText(dim.bytes_out, dim.send_us, 'while sending')]);
  }

  let requestsField = null;
  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    const dd = el('dd');
    if (value instanceof Node) dd.appendChild(value);
    else dd.textContent = String(value);
    fields.appendChild(dd);
    if (label === 'Backend requests') requestsField = dd;
  }

  renderBreakdown(op);
  document.getElementById('detail').hidden = false;
  if (dw || dim) loadOpRequests(op, requestsField);
}

/** `110 MB · 85 MB/s while downloading`. */
function transferText(bytes, us, what) {
  const rate = fmtRate(bytes, us, 1e6);
  return rate === '—' ? fmtBytes(bytes) : `${fmtBytes(bytes)} · ${rate} MB/s ${what}`;
}

/**
 * The operation's backend requests, fetched when its dialog opens: the counts
 * by kind for the Backend requests field, and the kept rows as a table with a
 * waterfall on the operation's timeline.
 */
async function loadOpRequests(op, requestsField) {
  perf.detailSeq = op.seq;
  const box = document.getElementById('detail-requests');
  let data;
  try {
    const res = await api(`api/perf/ops/${op.seq}/requests?generation=${perf.report.generation}`);
    if (perf.detailSeq !== op.seq) return;
    if (!res || !res.ok) {
      box.appendChild(el('p', 'perf-note', res && res.status === 404
        ? 'Request details are no longer held: the operation has left the record, or measurements were reset.'
        : 'Request details are unavailable.'));
      box.hidden = false;
      return;
    }
    data = await res.json();
  } catch (_) {
    return;
  }
  if (perf.detailSeq !== op.seq) return;

  // Counts by kind are exact only when every request kept its row.
  if (requestsField && !data.rows_dropped && !data.rows_evicted && data.rows.length) {
    const byKind = new Map();
    for (const row of data.rows) byKind.set(row.label, (byKind.get(row.label) || 0) + 1);
    const retries = op.dicomweb ? op.dicomweb.retries : 0;
    requestsField.textContent = [...byKind].map(([label, n]) => `${n} ${label}`).join(' + ')
      + (retries ? ` · ${retries} ${retries === 1 ? 'retry' : 'retries'}` : '');
  }

  if (data.rows_evicted) {
    box.appendChild(el('p', 'perf-note', 'Request details are no longer held; the phases above still are.'));
    box.hidden = false;
    return;
  }
  if (!data.rows.length) return;
  renderRequestRows(box, op, data);
  box.hidden = false;
}

// A request's outcome as the tab's outcome colours show it.
const REQUEST_OUTCOME_CLASS = { ok: 'success', failed: 'failure', aborted: 'aborted' };

// Waterfall segments: class, legend name, and the name for a DIMSE operation,
// in the order they occur.
const WATERFALL_SEGMENTS = [
  ['queued', 'waiting for a connection', 'permit and handshake'],
  ['upload', 'upload', 'send'],
  ['server', 'server', 'wait'],
  ['download', 'download', 'stream'],
];

// One DIMSE operation on one association, rather than one HTTP request: the
// same segments stand for other things.
const DIMSE_REQUEST_KINDS = new Set(['c_echo', 'c_find', 'c_get', 'c_move', 'c_store']);

function segmentName(cls, dimse) {
  const segment = WATERFALL_SEGMENTS.find(([c]) => c === cls);
  return dimse ? segment[2] : segment[1];
}

/** The spans of one request on the operation's clock, as [class, from, to]. */
function requestSegments(row) {
  const dimse = DIMSE_REQUEST_KINDS.has(row.kind);
  const sent = row.sent_us === null ? row.done_us : row.sent_us;
  const headers = row.headers_us === null ? row.done_us : row.headers_us;
  // Building a request takes microseconds; only a real wait for a connection
  // — or, for DIMSE, for a permit and a handshake — is worth a segment.
  const segments = sent - row.queued_us >= 1000 ? [['queued', row.queued_us, sent]] : [];
  if (row.uploaded_us !== null) {
    segments.push(['upload', sent, row.uploaded_us], ['server', row.uploaded_us, headers]);
  } else if (dimse && row.bytes_out > 0) {
    // A C-STORE's first response is its C-STORE-RSP, so the whole of it is a send.
    segments.push(['upload', sent, headers]);
  } else {
    segments.push(['server', sent, headers]);
  }
  // A STOW-RS or echo answer is not read, so nothing downloads.
  if (row.bytes_in > 0) segments.push(['download', headers, row.done_us]);
  return segments.filter(([, from, to]) => to > from);
}

/**
 * A long request path by its last segment: the instance or level it asks
 * for, which the UIDs before it would push out of the cell.
 */
function shortPath(path) {
  const cut = path.indexOf('?');
  const route = cut < 0 ? path : path.slice(0, cut);
  if (route.length <= 48) return path;
  return `…/${route.slice(route.lastIndexOf('/') + 1)}${cut < 0 ? '' : path.slice(cut)}`;
}

function renderRequestRows(box, op, data) {
  box.appendChild(el('h4', null, 'Backend requests'));
  if (data.rows_dropped) {
    box.appendChild(el('p', 'perf-note',
      `Showing ${data.rows.length} of ${data.requests}: failed and retried ones first, then the slowest.`));
  }

  const dimse = data.rows.every((row) => DIMSE_REQUEST_KINDS.has(row.kind));
  const legend = el('div', 'perf-legend');
  const present = new Set(data.rows.flatMap((row) => requestSegments(row).map(([cls]) => cls)));
  for (const [cls] of WATERFALL_SEGMENTS) {
    if (present.has(cls)) legend.appendChild(legendItem(`legend-swatch wf-${cls}`, segmentName(cls, dimse)));
  }
  box.appendChild(legend);

  const table = el('table', 'ctx-table req-table');
  const head = el('tr');
  for (const [text, cls, title] of [
    ['Timeline', 'wf-col', 'On the operation\'s timeline, from its start to its end'],
    ['Request', null, null],
    ['Status', null, null],
    ['Retries', 'num', null],
    [dimse ? 'Response' : 'Headers', 'num', dimse
      ? 'The PACS\'s first response after the request was sent'
      : 'Response headers after the first attempt was sent'],
    ['Duration', 'num', 'From queued to read to the end'],
    ['Size', 'num', null],
  ]) {
    const th = el('th', cls, text);
    if (title) th.title = title;
    head.appendChild(th);
  }
  table.appendChild(el('thead')).appendChild(head);

  const total = Math.max(op.total_us, 1);
  const tbody = el('tbody');
  for (const row of data.rows) {
    const tr = el('tr');
    const segments = requestSegments(row);

    const track = el('div', 'wf-track');
    for (const [cls, from, to] of segments) {
      const seg = el('span', `wf-seg wf-${cls}`);
      seg.style.left = `${Math.min(100, (100 * from) / total).toFixed(2)}%`;
      seg.style.width = `${Math.min(100, (100 * (to - from)) / total).toFixed(2)}%`;
      track.appendChild(seg);
    }
    const timeline = el('td', 'wf-col');
    timeline.appendChild(track);
    timeline.title = segments.map(([cls, from, to]) => `${segmentName(cls, dimse)} ${fmtUs(to - from)}`)
      .join(' · ') + ` — from ${fmtUs(row.queued_us)} after the operation started`;

    const request = el('td', 'req-path');
    request.appendChild(el('span', 'req-kind', `${row.label} ${row.method} `));
    request.appendChild(el('span', 'req-url', shortPath(row.path)));
    request.title = `${row.method} ${row.path}`;

    const statusText = row.status === null
      ? '—'
      : DIMSE_REQUEST_KINDS.has(row.kind)
        ? `0x${row.status.toString(16).toUpperCase().padStart(4, '0')}`
        : String(row.status);
    const status = el('td', `outcome ${REQUEST_OUTCOME_CLASS[row.outcome]}`,
      row.error || (row.outcome === 'aborted' ? `${statusText} · not read to the end` : statusText));
    if (row.error) status.title = row.error;

    const headers = row.headers_us !== null && row.sent_us !== null ? row.headers_us - row.sent_us : null;
    tr.append(
      timeline,
      request,
      status,
      el('td', 'num', row.retries || '—'),
      el('td', 'num', fmtUs(headers)),
      el('td', 'num', fmtUs(row.done_us - row.queued_us)),
      el('td', 'num', fmtBytes(row.bytes_in || row.bytes_out)),
    );
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  box.appendChild(table);
}

/** One line per SOP class: its standard name where known, how many, its UID. */
function sopClassLines(classes) {
  const box = el('div', 'sop-classes');
  for (const c of classes) {
    const line = el('div', null, c.name || c.uid);
    if (classes.length > 1 || c.count > 1) line.appendChild(el('span', 'sop-count', ` × ${c.count}`));
    if (c.name) line.appendChild(el('span', 'sop-uid', c.uid));
    box.appendChild(line);
  }
  return box;
}

/** Where the operation's time went, one bar per part of the total. */
function renderBreakdown(op) {
  const box = document.getElementById('detail-breakdown');
  clear(box);
  const parts = [
    ['Receive', op.receive_us, 'Receiving the request payload'],
    ['Backend', op.backend_us, 'Waiting on the backend'],
  ];
  if (op.archive) {
    // Measured inside the archive's own worker threads. For a retrieve of many
    // instances, files are read ahead while earlier ones are still delivered,
    // so these can add up to more than the backend wait above.
    parts.push(
      ['database', op.archive.db_us, 'SQLite: a connection from the pool, then the query or insert', true],
      ['files', op.archive.file_us, 'Reading or writing the instance files', true],
      ['thread wait', op.archive.queue_us, 'Waiting for a worker thread to start the archive task', true],
      ['resume', op.archive.resume_us,
        'The archive result was ready; waiting for the request to be scheduled again to pick it up', true],
    );
  }
  if (op.dicomweb) {
    // Wall time with at least one request in the phase; parallel requests
    // overlap, so these can add up to more than the backend wait above.
    for (const [key, , name, hint] of DICOMWEB_PHASES) {
      if (op.dicomweb[key] > 0) parts.push([name, op.dicomweb[key], hint, true]);
    }
  }
  if (op.dimse) {
    // As above, per association: a parallel retrieve overlaps them.
    for (const [key, , name, hint] of DIMSE_PHASES) {
      if (op.dimse[key] > 0) parts.push([name, op.dimse[key], hint, true]);
    }
  }
  if (op.script_us != null) {
    parts.push(['Script', op.script_us,
      'Pipeline script hooks: on_receive before the response, on_stored after it (it holds up the next request)']);
  }
  parts.push(
    ['Gateway', op.gateway_us, 'Decoding, transcoding, encoding and scheduling in the gateway'],
    ['Delivery', op.delivery_us, 'Writing the response to the requester or destination'],
  );
  const total = Math.max(op.total_us, 1);
  for (const [label, us, hint, sub] of parts) {
    const share = (100 * us) / total;
    const row = el('div', sub ? 'breakdown-row sub' : 'breakdown-row');
    row.title = hint;
    const track = el('span', 'breakdown-track');
    const bar = el('span', 'breakdown-bar');
    bar.style.width = `${Math.min(100, share).toFixed(1)}%`;
    track.appendChild(bar);
    row.append(
      el('span', 'breakdown-label', label),
      track,
      el('span', 'breakdown-value', `${fmtUs(us)} · ${Math.round(share)} %`),
    );
    box.appendChild(row);
  }
  box.hidden = false;
}

export async function resetPerf() {
  if (!window.confirm('Discard all performance measurements of this instance?')) return;
  try {
    const res = await api('api/perf/reset', { method: 'POST' });
    if (!res) return;
    if (!res.ok) {
      const body = await res.json().catch(() => ({}));
      window.alert(body.error || `Reset failed (${res.status})`);
      return;
    }
  } catch (e) {
    window.alert(`Reset failed: ${e}`);
    return;
  }
  loadPerf();
}
