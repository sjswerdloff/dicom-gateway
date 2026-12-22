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
 * The detail pane, and the dialog that shows an instance's content.
 */

import {
  KEYWORDS, TAG, detail, el, first, personName, plural, requestUrl, sopClassName,
  values
} from './common.js';
import { focused, load } from './tree.js';

// ── Detail pane ───────────────────────────────────────────────────────────

const LEVELS = [
  ['patient', 'Patient'],
  ['study', 'Study'],
  ['series', 'Series'],
  ['instance', 'Instance'],
];

export function renderDetail() {
  if (!focused) {
    detail.replaceChildren(el('p', { class: 'empty',
      text: 'Select an entry to see the queries and attributes of every level.' }));
    return;
  }

  const path = [];
  for (let n = focused; n; n = n.parent) path.unshift(n);

  const sections = LEVELS.map(([kind, title]) => {
    const node = path.find((n) => n.kind === kind);
    if (!node) {
      return el('section', { class: 'level unset' },
        el('h2', { text: title }),
        el('p', { class: 'empty', text: '—' }));
    }
    return el('section', { class: 'level' },
      el('h2', { text: title }),
      node.requests.map(renderRequest),
      node.kind === 'patient' && node.names.size > 1
        ? el('p', { class: 'warn', text: `This ID carries ${node.names.size} names: `
            + [...node.names].map(personName).join('; ') })
        : null,
      renderAttributes(node.data),
      node.state === 'stale'
        ? el('p', { class: 'warn', text: 'No longer in the archive: removed after the search.' })
        : null);
  });

  const actions = [];
  if (focused.kind !== 'instance' && focused.kind !== 'patient' && focused.state === 'loaded') {
    const reload = el('button', { type: 'button', text: `Query ${focused.kind === 'study' ? 'series' : 'instances'} again` });
    reload.addEventListener('click', () => {
      focused.children = null;
      focused.expanded = false;
      load(focused);
    });
    actions.push(reload);
  }

  detail.replaceChildren(...sections, actions.length ? el('div', { class: 'actions' }, actions) : '');
}

function renderRequest(req) {
  const url = requestUrl(req);
  const line = el('div', { class: 'line' },
    el('span', { text: 'GET' }),
    el('span', { class: 'url', text: url }));
  if (navigator.clipboard) {
    const copy = el('button', { type: 'button', class: 'small', text: 'Copy' });
    copy.addEventListener('click', () => {
      navigator.clipboard.writeText(new URL(url, location.href).href).then(
        () => { copy.textContent = 'Copied'; setTimeout(() => { copy.textContent = 'Copy'; }, 1200); },
        () => { copy.textContent = 'Failed'; });
    });
    line.append(copy);
  }
  const keys = [
    ...Object.entries(req.pathKeys).map(([k, v]) => [k, v, ' (path)']),
    ...Object.entries(req.params).map(([k, v]) => [k, v, '']),
  ];
  return el('div', { class: 'request' },
    line,
    keys.map(([k, v, where]) => el('div', { class: 'param' }, el('b', { text: k }), ` = ${v}${where}`)));
}

function renderAttributes(data) {
  const rows = Object.keys(data).sort().map((tag) => {
    const upper = tag.toUpperCase();
    const value = values(data, tag).join('\\');
    const cell = el('td', { class: 'value', text: value || '—' });
    if (upper === TAG.SOPClassUID && value) {
      sopClassName(value).then((name) => { if (name) cell.textContent = `${value} (${name})`; });
    }
    return el('tr', {},
      el('td', { class: 'tag', text: `(${upper.slice(0, 4)},${upper.slice(4)})` }),
      el('td', { class: 'name', text: KEYWORDS[upper] || '' }),
      cell);
  });
  return el('table', { class: 'attrs' }, el('tbody', {}, rows));
}

// ── Instance content ──────────────────────────────────────────────────────
//
// Every attribute of one instance, as the gateway reads it from the stored
// file: tag, dictionary name, VR, VM and value, sequence items nested.

const dumpDialog = document.getElementById('dump');
const dumpInfo = document.getElementById('dump-info');
const dumpNotes = document.getElementById('dump-notes');
const dumpRows = document.getElementById('dump-rows');
const dumpFilter = document.getElementById('dump-filter');
let dumpGeneration = 0;

document.getElementById('dump-close').addEventListener('click', () => dumpDialog.close());
dumpDialog.addEventListener('close', () => {
  if (focused && focused.li) focused.li.focus();
});
// A click on the backdrop lands on the dialog itself.
dumpDialog.addEventListener('click', (e) => {
  if (e.target === dumpDialog) dumpDialog.close();
});

function dumpRow(row) {
  const tr = el('tr', { class: row.tag === '(FFFE,E000)' ? 'item' : '' },
    el('td', { class: 'tag' }),
    el('td', { class: 'name', text: row.name }),
    el('td', { class: 'vr', text: row.vr }),
    el('td', { class: 'vm', text: row.vm }),
    el('td', { class: 'value', text: row.value }));
  const tag = tr.firstChild;
  tag.textContent = row.tag;
  tag.style.setProperty('padding-left', `${row.depth * 16}px`);
  tr.dataset.search = `${row.tag} ${row.name} ${row.value}`.toLowerCase();
  return tr;
}

function groupRow(title) {
  return el('tr', { class: 'group' }, el('td', { colspan: '5', text: title }));
}

function applyDumpFilter() {
  const needle = dumpFilter.value.trim().toLowerCase();
  for (const tr of dumpRows.children) {
    if (tr.classList.contains('group')) continue;
    tr.hidden = needle !== '' && !tr.dataset.search.includes(needle);
  }
}
dumpFilter.addEventListener('input', applyDumpFilter);

export async function showDump(node) {
  const gen = ++dumpGeneration;
  const sop = first(node.data, TAG.SOPInstanceUID);
  dumpInfo.textContent = sop;
  dumpNotes.textContent = '';
  dumpRows.replaceChildren(el('tr', {}, el('td', { colspan: '5' }, el('span', { class: 'spinner' }), ' Reading…')));
  dumpFilter.value = '';
  if (!dumpDialog.open) dumpDialog.showModal();
  dumpFilter.focus();

  let dump;
  try {
    const res = await fetch(`api/instances/${encodeURIComponent(sop)}/dump`, {
      headers: { Accept: 'application/json' },
    });
    dump = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(dump.error || `${res.status} ${res.statusText}`);
  } catch (e) {
    if (gen !== dumpGeneration) return;
    dumpRows.replaceChildren(el('tr', {}, el('td', { colspan: '5', class: 'value', text: e.message })));
    return;
  }
  if (gen !== dumpGeneration) return;

  sopClassName(first(node.data, TAG.SOPClassUID)).then((name) => {
    if (gen === dumpGeneration) {
      dumpInfo.textContent = [name, sop, dump.transfer_syntax].filter(Boolean).join(' · ');
    }
  });
  dumpNotes.textContent = dump.notes.join(' ');
  const rows = [];
  if (dump.meta.length) {
    rows.push(groupRow('File Meta Information'), ...dump.meta.map(dumpRow));
  }
  rows.push(groupRow(`Dataset — ${plural(dump.rows.length, 'row')}`), ...dump.rows.map(dumpRow));
  dumpRows.replaceChildren(...rows);
  applyDumpFilter();
}
