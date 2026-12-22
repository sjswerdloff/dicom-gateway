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
 * The live view: the connection to the gateway, its identity and configuration, the
 * topology diagram, and the transfers table.
 */

import {
  MAX_TRANSFERS, RECONNECT_MS, api, clear, el, emptyRow, fmtDuration, fmtTime, orDash,
  shortenUid, state, toLogin
} from './common.js';
import { assocLive, panelShown, renderAssocs, resetDetailModal } from './assocs.js';
import { appendLogs } from './logs.js';
import { loadSubscriptions } from './subscriptions.js';
import { setTabAvailable } from './tabs.js';

// ── Connection ──────────────────────────────────────────────────────────────

function setStatus(kind, text) {
  const dot = document.getElementById('conn-dot');
  dot.className = `dot ${kind}`;
  document.getElementById('conn-text').textContent = text;
}

export function connect() {
  if (state.source) state.source.close();

  const url = `api/events?since_log_seq=${state.logSeq}&since_xfer_seq=${state.xferSeq}`;
  const source = new EventSource(url);
  state.source = source;

  source.addEventListener('hello', (ev) => {
    setStatus('live', 'live');
    state.hello = JSON.parse(ev.data);
    renderIdentity();
    renderConfig();
    loadSubscriptions();
  });

  source.addEventListener('snapshot', (ev) => {
    setStatus('live', 'live');
    applySnapshot(JSON.parse(ev.data));
  });

  source.addEventListener('error', async () => {
    // The feed also ends deliberately when the gateway shuts down or the
    // session expires, and EventSource reports all three the same way — it
    // cannot see a status code. A route that can settles which it was.
    setStatus('offline', 'reconnecting…');
    source.close();

    try {
      const res = await fetch('api/hello');
      if (res.status === 401) {
        toLogin();
        return;
      }
    } catch (_) {
      /* the gateway is down; keep retrying below */
    }

    clearTimeout(state.reconnectTimer);
    state.reconnectTimer = setTimeout(connect, RECONNECT_MS);
  });
}

// ── Identity and configuration ──────────────────────────────────────────────

function renderIdentity() {
  // The heading is the configured name, rendered by the server; the file name
  // then moves into the meta line. Without a name the heading is the file.
  const meta = document.getElementById('identity-meta');
  if (!meta.dataset.configFile) {
    document.getElementById('instance').textContent = state.hello.cfg.config_name || state.hello.instance;
  }
  updateUptime();
}

export function updateUptime() {
  const h = state.hello;
  if (!h) return;
  const uptime = fmtDuration(Date.now() / 1000 - h.started_unix);
  const meta = document.getElementById('identity-meta');
  const file = meta.dataset.configFile ? `${meta.dataset.configFile} · ` : '';
  meta.textContent = `${file}v${h.version} · pid ${h.pid} · up ${uptime}`;
}

/**
 * One box in the topology.
 *
 * Every box is drawn whether or not this instance uses it, so the picture has
 * the same shape everywhere and an operator can see at a glance which of the
 * three frontends and three backends this deployment actually runs. An unused
 * one is greyed and connects to nothing.
 *
 * `key` names it so the connector drawing can find its anchors; `active`
 * decides both the styling and whether a line ever reaches it.
 */
function box(key, role, title, active, tags, lines) {
  const node = el('div', active ? 'card' : 'card inactive');
  node.dataset.box = key;
  node.dataset.role = role;
  node.dataset.active = String(active);

  const head = el('div', 'card-title');
  head.appendChild(el('span', null, title));
  if (active) {
    for (const tag of tags) head.appendChild(el('span', `tag ${tag.kind}`, tag.text));
  }
  node.appendChild(head);

  if (active) {
    for (const line of lines) node.appendChild(el('div', 'card-line', line));
  } else {
    node.appendChild(el('div', 'card-line', 'not configured'));
  }

  // No counter on a box that cannot count anything: "0 ops" on something that
  // is not running reads as idle rather than as absent.
  const counter = active ? el('div', 'card-active', '') : null;
  if (counter) node.appendChild(counter);

  return { node, counter };
}

const counters = {};

/**
 * The archive browser's URL, or null when it is not served.
 *
 * It listens on a port of its own, plain HTTP. A wildcard bind address is not
 * somewhere to point a browser, so the host this page was loaded from stands in.
 */
function archiveBrowserUrl() {
  const meta = document.querySelector('meta[name="archive-browser"]');
  const addr = meta && meta.content;
  if (!addr) return null;
  const split = addr.lastIndexOf(':');
  let host = addr.slice(0, split);
  const port = addr.slice(split + 1);
  if (host === '0.0.0.0' || host === '[::]') {
    host = location.hostname;
  }
  return `http://${host}:${port}/`;
}

function renderConfig() {
  const cfg = state.hello.cfg;

  const frontend = document.getElementById('frontend-cards');
  const backend = document.getElementById('backend-cards');
  clear(frontend);
  clear(backend);

  const fhirActive = Boolean(cfg.fhir_frontend_path || cfg.fhir_remote_endpoint);

  const scp = box('scp', 'frontend', 'DIMSE SCP', Boolean(cfg.dimse_scp),
    cfg.dimse_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [orDash(cfg.dimse_scp)]);
  counters.assoc = scp.counter;
  frontend.appendChild(scp.node);

  const dw = box('dicomweb-frontend', 'frontend', 'DICOMWeb server', Boolean(cfg.dicomweb_frontend),
    cfg.dicomweb_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [orDash(cfg.dicomweb_frontend), orDash(cfg.dicomweb_frontend_path)]);
  counters.http = dw.counter;
  document.getElementById('http-requests').hidden = !cfg.dicomweb_frontend;
  frontend.appendChild(dw.node);

  const fhir = box('fhir', 'frontend', 'FHIR R4', fhirActive,
    cfg.dicomweb_tls ? [{ kind: 'tls', text: 'TLS' }] : [],
    [
      cfg.fhir_frontend_path
        ? `local ${cfg.fhir_frontend_path}`
        : `remote → ${cfg.fhir_remote_endpoint}`,
      'Patient, ImagingStudy',
    ]);
  frontend.appendChild(fhir.node);

  const archive = box('archive', 'backend', 'Archive', Boolean(cfg.archive),
    cfg.auth_enabled ? [{ kind: 'jwt', text: 'JWT' }] : [],
    [orDash(cfg.archive)]);
  counters.archive = archive.counter;
  const browserUrl = archiveBrowserUrl();
  if (cfg.archive && browserUrl) {
    const line = el('div', 'card-line');
    const link = el('a', 'link', 'Archive browser →');
    link.href = browserUrl;
    link.target = '_blank';
    link.rel = 'noopener';
    line.appendChild(link);
    archive.node.insertBefore(line, archive.counter);
  }
  backend.appendChild(archive.node);

  const dwc = box('dicomweb-backend', 'backend', 'DICOMWeb client', Boolean(cfg.dicomweb_backend),
    [], [orDash(cfg.dicomweb_backend)]);
  counters.dwBackend = dwc.counter;
  backend.appendChild(dwc.node);

  const scu = box('dimse-scu', 'backend', 'DIMSE SCU', Boolean(cfg.dimse_scu),
    [], [orDash(cfg.dimse_scu)]);
  counters.scu = scu.counter;
  backend.appendChild(scu.node);

  renderTls(cfg.frontend_tls_cert);
  setTabAvailable('TLS', Boolean(cfg.frontend_tls_cert));
  setTabAvailable('Subscriptions', Boolean(cfg.archive));
  setTabAvailable('SOP Classes', Boolean(cfg.sop_classes_learned || cfg.sop_classes_negotiation));

  drawTopology();
}

// ── Topology connectors ─────────────────────────────────────────────────────
//
// The boxes are ordinary elements so their counters can keep updating; only the
// lines between them are SVG, drawn from the boxes' measured positions. That
// way a longer AE title or a wrapped path moves the line with it instead of
// leaving it pointing at where the box used to be.

/** Curve from a left box's right edge to a point, bending rather than cutting across. */
function bend(from, to) {
  const midway = (from.x + to.x) / 2;
  return `M ${from.x} ${from.y} C ${midway} ${from.y}, ${midway} ${to.y}, ${to.x} ${to.y}`;
}

function anchors(container) {
  const base = container.getBoundingClientRect();
  const out = {};
  // Inactive boxes are drawn but never wired: a line to something that is not
  // configured would claim a route this gateway does not have.
  for (const node of container.querySelectorAll('[data-box][data-active="true"]')) {
    const r = node.getBoundingClientRect();
    out[node.dataset.box] = {
      right: { x: r.right - base.left, y: r.top + r.height / 2 - base.top },
      left: { x: r.left - base.left, y: r.top + r.height / 2 - base.top },
    };
  }
  return { base, out };
}

export function drawTopology() {
  const container = document.getElementById('topology');
  const svg = document.getElementById('topology-links');
  if (!container || !svg) return;

  const { base, out } = anchors(container);
  // A hidden tab measures as zero; the redraw on tab change handles it.
  if (base.width === 0) return;

  svg.setAttribute('viewBox', `0 0 ${base.width} ${base.height}`);
  svg.setAttribute('width', base.width);
  svg.setAttribute('height', base.height);
  svg.replaceChildren();

  const target = out['archive'] || out['dicomweb-backend'] || out['dimse-scu'];
  if (!target) return;

  const draw = (d, className) => {
    const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    path.setAttribute('d', d);
    path.setAttribute('class', className);
    svg.appendChild(path);
  };

  // The DICOM frontends share one route into the backend: they are two doors
  // into the same store, and drawing them as two independent arrows would
  // suggest two independent paths through the gateway.
  const dicom = ['scp', 'dicomweb-frontend'].map((k) => out[k]).filter(Boolean);

  if (dicom.length > 1) {
    const junction = {
      x: (dicom[0].right.x + target.left.x) / 2,
      y: dicom.reduce((sum, a) => sum + a.right.y, 0) / dicom.length,
    };
    for (const source of dicom) draw(bend(source.right, junction), 'link');
    draw(bend(junction, target.left), 'link');

    const dot = document.createElementNS('http://www.w3.org/2000/svg', 'circle');
    dot.setAttribute('cx', junction.x);
    dot.setAttribute('cy', junction.y);
    dot.setAttribute('r', 3.5);
    dot.setAttribute('class', 'link-junction');
    svg.appendChild(dot);
  } else if (dicom.length === 1) {
    draw(bend(dicom[0].right, target.left), 'link');
  }

  // FHIR reaches the archive on its own account rather than through the
  // DICOM path, so it gets its own line.
  if (out['fhir']) draw(bend(out['fhir'].right, target.left), 'link link-fhir');
}

/** Fill the TLS tab; whether it is reachable at all is `setTabAvailable`'s call. */
function renderTls(cert) {
  const fields = document.getElementById('tls-fields');
  clear(fields);
  if (!cert) return;

  const rows = [
    ['Certificate', cert.cert_path],
    ['Key', cert.key_path],
    ['Subject', cert.subject],
    ['Issuer', cert.issuer],
    ['Serial', cert.serial],
    ['Not before', cert.not_before],
    ['Not after', cert.not_after],
    ['SANs', cert.sans && cert.sans.length ? cert.sans.join(', ') : null],
    ['Parse error', cert.parse_error],
  ];

  for (const [label, value] of rows) {
    if (!value) continue;
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }
}

// ── Snapshot application ────────────────────────────────────────────────────

function applySnapshot(snap) {
  const previousLogSeq = state.logSeq;

  appendLogs(snap.logs, previousLogSeq);
  appendTransfers(snap.incoming, 'incoming');
  appendTransfers(snap.outgoing, 'outgoing');

  state.logSeq = snap.log_seq;
  state.xferSeq = snap.xfer_seq;

  assocLive.open = snap.scp_assocs;
  assocLive.closed = snap.closed_scp_assocs || [];
  if (panelShown('Associations')) renderAssocs();
  setCounter(counters.http, snap.http_active, 'req');
  setCounter(counters.scu, snap.scu_active, 'ops');
  setCounter(counters.dwBackend, snap.dw_backend_active, 'ops');
  setCounter(counters.archive, snap.archive_active, 'ops');
  setCounter(counters.assoc, snap.scp_assocs.length, 'assoc');
  updateUptime();
}

function setCounter(node, value, unit) {
  if (node) node.textContent = `${value} ${unit}`;
}

// ── Transfers ───────────────────────────────────────────────────────────────

function appendTransfers(entries, direction) {
  if (!entries.length) return;

  const list = state[direction];
  for (const entry of entries) {
    list.unshift(entry);
    state.transfersBySeq.set(`${direction}:${entry.seq}`, entry);
  }
  while (list.length > MAX_TRANSFERS) {
    const dropped = list.pop();
    state.transfersBySeq.delete(`${direction}:${dropped.seq}`);
  }
  renderTransfers();
}

/**
 * Both directions in one list, newest first.
 *
 * Incoming and outgoing are two halves of the same story — an instance arrives
 * and is forwarded — and reading them side by side meant comparing timestamps
 * across two tables.
 */
export function renderTransfers() {
  const table = document.getElementById('transfer-table');
  const filter = document.getElementById('transfer-filter').value;

  const rows = [];
  if (filter !== 'out') {
    for (const entry of state.incoming) rows.push({ entry, direction: 'incoming' });
  }
  if (filter !== 'in') {
    for (const entry of state.outgoing) rows.push({ entry, direction: 'outgoing' });
  }
  rows.sort((a, b) => b.entry.unix_ms - a.entry.unix_ms);

  document.getElementById('transfer-count').textContent = rows.length;

  if (!rows.length) {
    emptyRow(table, 4, 'no transfers yet');
    return;
  }

  const body = table.tBodies[0];
  clear(body);
  for (const { entry, direction } of rows) {
    const tr = el('tr');
    tr.dataset.key = `${direction}:${entry.seq}`;

    const time = el('td', 'col-time', fmtTime(entry.unix_ms));

    const dir = el('td', `col-dir ${direction}`, direction === 'incoming' ? '↓ in' : '↑ out');
    dir.title = direction;

    const uid = el('td', null, shortenUid(entry.sop_instance_uid, 40));
    uid.title = entry.sop_instance_uid;

    const peer = el('td', 'col-peer', orDash(entry.peer_aet || entry.peer_addr));
    peer.title = `${entry.peer_aet} ${entry.peer_addr}`.trim();

    tr.append(time, dir, uid, peer);
    body.appendChild(tr);
  }
}

export async function showDetail(key) {
  const entry = state.transfersBySeq.get(key);
  if (!entry) return;

  const fields = resetDetailModal(entry.incoming ? 'Incoming transfer' : 'Outgoing transfer', false);

  const rows = [
    ['SOP instance', entry.sop_instance_uid],
    ['Study UID', orDash(entry.study_instance_uid)],
    ['Series UID', orDash(entry.series_instance_uid)],
    ['SOP class', entry.sop_class_uid],
    ['Protocol', entry.protocol === 'dimse' ? 'DIMSE' : 'DICOMWeb'],
    [entry.incoming ? 'Source AE' : 'Destination AE', orDash(entry.peer_aet)],
    [entry.incoming ? 'Source address' : 'Destination address', orDash(entry.peer_addr)],
    ['Time', new Date(entry.unix_ms).toLocaleString()],
  ];

  for (const [label, value] of rows) {
    fields.appendChild(el('dt', null, label));
    fields.appendChild(el('dd', null, value));
  }

  document.getElementById('detail').hidden = false;

  // The SOP class dictionary stays on the server, so the page carries no copy
  // of it that could fall out of step with the gateway's own.
  if (entry.sop_class_uid) {
    try {
      const res = await api(`api/sop-class?uid=${encodeURIComponent(entry.sop_class_uid)}`);
      if (!res || !res.ok) return;
      const answer = await res.json();
      if (!answer.name) return;
      const dds = fields.querySelectorAll('dd');
      if (dds[3]) dds[3].textContent = `${entry.sop_class_uid} (${answer.name})`;
    } catch (_) {
      /* the UID alone is still useful */
    }
  }
}
