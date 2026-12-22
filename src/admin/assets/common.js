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
 * Shared by every part of the page: constants, the session, the live state, DOM
 * helpers and resizable table columns.
 */

export const LEVELS = ['trace', 'debug', 'info', 'warn', 'error'];
export const MAX_LOGS = 1000;
export const MAX_TRANSFERS = 200;
export const RECONNECT_MS = 2000;

function meta(name) {
  const tag = document.querySelector(`meta[name="${name}"]`);
  return tag ? tag.content : '';
}

/** CSRF token and signed-in account, injected into the page by the server. */
export const session = {
  get csrf() { return meta('csrf-token'); },
  get user() { return meta('admin-user'); },
};

export const state = {
  hello: null,
  logSeq: 0,
  xferSeq: 0,
  logs: [],
  incoming: [],
  outgoing: [],
  transfersBySeq: new Map(),
  source: null,
  reconnectTimer: null,
};

// ── Small DOM helpers ───────────────────────────────────────────────────────

export function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

export function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

export function emptyRow(table, colspan, text) {
  const body = table.tBodies[0];
  clear(body);
  const tr = el('tr', 'empty');
  const td = el('td', null, text);
  td.colSpan = colspan;
  tr.appendChild(td);
  body.appendChild(tr);
}

export function fmtTime(unixMs) {
  const d = new Date(unixMs);
  const p = (n, w) => String(n).padStart(w, '0');
  return `${p(d.getHours(), 2)}:${p(d.getMinutes(), 2)}:${p(d.getSeconds(), 2)}.${p(d.getMilliseconds(), 3)}`;
}

export function fmtDuration(seconds) {
  seconds = Math.max(0, Math.floor(seconds));
  const d = Math.floor(seconds / 86400);
  const h = Math.floor((seconds % 86400) / 3600);
  const m = Math.floor((seconds % 3600) / 60);
  const s = seconds % 60;
  if (d) return `${d}d ${h}h ${m}m`;
  if (h) return `${h}h ${m}m ${s}s`;
  if (m) return `${m}m ${s}s`;
  return `${s}s`;
}

/** Middle-ellipsis, so the distinguishing tail of a UID stays visible. */
export function shortenUid(uid, max) {
  if (!uid) return '—';
  if (uid.length <= max) return uid;
  const avail = max - 3;
  const left = Math.ceil(avail / 2);
  const right = avail - left;
  return `${uid.slice(0, left)}...${uid.slice(uid.length - right)}`;
}

export function orDash(value) {
  return value === null || value === undefined || value === '' ? '—' : value;
}

/** Send the browser to the login page; the session is gone or never existed. */
export function toLogin() {
  window.location.href = 'login';
}

/**
 * fetch(), with the CSRF token attached and an expired session handled once.
 *
 * Returns null when the caller should stop what it was doing because the page
 * is already navigating away.
 */
export async function api(path, options = {}) {
  const headers = Object.assign({ 'X-CSRF-Token': session.csrf }, options.headers || {});
  const res = await fetch(path, Object.assign({}, options, { headers }));
  if (res.status === 401) {
    toLogin();
    return null;
  }
  return res;
}

// ── Resizable columns ───────────────────────────────────────────────────────
//
// A handle sits on the border between two headings, and dragging it moves that
// border. One column is marked `data-flex` and takes whatever width is left;
// dragging a border next to it resizes the fixed column on the other side, so
// the flexible one never needs a width of its own. Widths are remembered per
// browser — they are a matter of taste, not of this gateway's state.

const MIN_COLUMN = 48;
// Never squeeze the flexible column below this; it holds the UID.
const MIN_FLEX_COLUMN = 140;

function loadWidths(key) {
  try {
    return JSON.parse(localStorage.getItem(key) || '{}') || {};
  } catch (_) {
    return {};
  }
}

function saveWidths(key, widths) {
  try {
    localStorage.setItem(key, JSON.stringify(widths));
  } catch (_) {
    // Storage blocked or full: the widths simply do not survive a reload.
  }
}

export function makeResizable(table, storageKey) {
  const cols = Array.from(table.querySelectorAll('colgroup col'));
  const heads = Array.from(table.tHead.rows[0].cells);
  const flex = cols.findIndex((col) => 'flex' in col.dataset);

  const saved = loadWidths(storageKey);
  cols.forEach((col, i) => {
    const width = saved[col.dataset.col];
    if (i !== flex && Number.isFinite(width)) col.style.width = `${width}px`;
  });

  const remember = () => {
    const widths = {};
    cols.forEach((col, i) => {
      if (i !== flex && col.style.width.endsWith('px')) {
        widths[col.dataset.col] = parseInt(col.style.width, 10);
      }
    });
    saveWidths(storageKey, widths);
  };

  // No handle after the last heading: its right edge is the table's.
  heads.slice(0, -1).forEach((th, border) => {
    const handle = el('span', 'col-resize');
    handle.title = 'Drag to resize · double-click to reset';
    th.appendChild(handle);

    handle.addEventListener('pointerdown', (ev) => {
      if (ev.button !== 0) return;
      ev.preventDefault();
      ev.stopPropagation();

      // The border between `border` and `border + 1`: move whichever side is
      // not the flexible column. Growing the right-hand column means dragging
      // left, hence the sign.
      const target = border === flex ? border + 1 : border;
      const sign = target === border ? 1 : -1;
      const col = cols[target];

      const startX = ev.clientX;
      const startWidth = heads[target].getBoundingClientRect().width;
      const flexWidth = flex >= 0 ? heads[flex].getBoundingClientRect().width : Infinity;
      const maxWidth = startWidth + Math.max(0, flexWidth - MIN_FLEX_COLUMN);

      handle.setPointerCapture(ev.pointerId);
      handle.classList.add('active');
      table.classList.add('resizing');

      const move = (e) => {
        const width = startWidth + sign * (e.clientX - startX);
        col.style.width = `${Math.round(Math.min(maxWidth, Math.max(MIN_COLUMN, width)))}px`;
      };
      const end = () => {
        handle.removeEventListener('pointermove', move);
        handle.classList.remove('active');
        table.classList.remove('resizing');
        remember();
      };
      handle.addEventListener('pointermove', move);
      handle.addEventListener('pointerup', end, { once: true });
      handle.addEventListener('pointercancel', end, { once: true });
    });

    // Clearing the inline width hands the column back to the stylesheet's
    // default, which is where the defaults live.
    handle.addEventListener('dblclick', (ev) => {
      ev.stopPropagation();
      for (const col of cols) col.style.width = '';
      saveWidths(storageKey, {});
    });

    // A click that ends a drag must not reach anything listening on the table.
    handle.addEventListener('click', (ev) => ev.stopPropagation());
  });
}
