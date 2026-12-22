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
 * The tree: its model, the search that fills it, rendering and loading its
 * rows, sizes on disk, and selection and keyboard navigation.
 */

import {
  BASE, CHILD_LIMIT, PATIENT_TAGS, STUDY_LIMIT, TAG, bytes, date, el, first, input,
  number, personName, plural, qido, request, setStatus, sopClassName, tree, treeEmpty,
  values
} from './common.js';
import {
  basketChanged, isTicked, tick, tickRange, untickGone, updateCheck
} from './basket.js';
import { renderDetail, showDump } from './detail.js';
import { updateSendBar } from './send.js';

// ── Model ─────────────────────────────────────────────────────────────────
//
// A node is a plain object:
//   kind       'patient' | 'study' | 'series' | 'instance'
//   depth      0..3
//   parent     node or null
//   data       the DICOM JSON object (for a patient: its patient attributes)
//   requests   the QIDO-RS requests that produced this node
//   children   null until loaded, then an array of nodes
//   state      'idle' | 'loading' | 'loaded' | 'error' | 'stale'
//   expanded   whether its children are shown
//   more       for a loaded study/series: whether the server has more children
//   li         its tree item

/** Search generation: a response for an older search is dropped. */
let generation = 0;
let searchRequests = [];
export let focused = null;
export const nodeOf = new WeakMap();

function expandable(node) {
  return node.kind !== 'instance' && node.state !== 'stale';
}

/** The request listing this node's children. */
function childRequest(node) {
  const study = first(node.kind === 'study' ? node.data : node.parent.data, TAG.StudyInstanceUID);
  if (node.kind === 'study') {
    return request(
      `${BASE}/studies/${encodeURIComponent(study)}/series`,
      { StudyInstanceUID: study },
      {},
    );
  }
  const series = first(node.data, TAG.SeriesInstanceUID);
  return request(
    `${BASE}/studies/${encodeURIComponent(study)}/series/${encodeURIComponent(series)}/instances`,
    { StudyInstanceUID: study, SeriesInstanceUID: series },
    {},
  );
}

function makeNode(kind, parent, data, requests) {
  return {
    kind,
    depth: parent ? parent.depth + 1 : 0,
    parent,
    data,
    requests,
    children: null,
    state: 'idle',
    expanded: false,
    more: false,
    li: null,
  };
}

function sortChildren(node) {
  const key = {
    series: (n) => number(first(n.data, TAG.SeriesNumber)),
    instance: (n) => number(first(n.data, TAG.InstanceNumber)),
  };
  const k = node.children[0] && key[node.children[0].kind];
  if (k) node.children.sort((a, b) => k(a) - k(b));
}

// ── Search ────────────────────────────────────────────────────────────────

async function runSearch(term) {
  const gen = ++generation;
  focused = null;
  tree.replaceChildren();
  treeEmpty.hidden = true;
  renderDetail();
  updateSendBar();

  // QIDO-RS has no escaping: a term that already holds a wildcard is taken as
  // the pattern the operator meant. Anything else is a substring search.
  const pattern = /[*?]/.test(term) ? term : `*${term}*`;
  searchRequests = [
    request(`${BASE}/studies`, {}, { PatientName: pattern, limit: String(STUDY_LIMIT) }),
    request(`${BASE}/studies`, {}, { PatientID: pattern, limit: String(STUDY_LIMIT) }),
  ];

  setStatus(el('span', { class: 'spinner' }), ' Searching…');

  let results;
  try {
    // "Name or ID" is two searches: QIDO-RS matches all keys, never any.
    results = await Promise.all(searchRequests.map((req) => qido(req)));
  } catch (e) {
    if (gen !== generation) return;
    setStatus(el('span', { class: 'error', text: `Search failed: ${e.message}` }));
    treeEmpty.hidden = false;
    treeEmpty.textContent = 'No results.';
    return;
  }
  if (gen !== generation) return;

  // Merge on StudyInstanceUID, remembering which request found each study.
  const studies = new Map();
  results.forEach((result, i) => {
    for (const obj of result.items) {
      const uid = first(obj, TAG.StudyInstanceUID);
      if (!uid) continue;
      if (!studies.has(uid)) studies.set(uid, { data: obj, requests: [] });
      studies.get(uid).requests.push(searchRequests[i]);
    }
  });

  const patients = groupPatients([...studies.values()]);
  for (const patient of patients) tree.append(renderNode(patient));
  loadSizes(patients.flatMap((p) => p.children));

  const truncated = results.some((r) => r.truncated);
  const summary = `${plural(studies.size, 'study', 'studies')} · ${plural(patients.length, 'patient')}`;
  setStatus(
    summary,
    truncated
      ? el('span', {
          class: 'warn',
          text: ` — only the first ${STUDY_LIMIT} matches of each search are shown; narrow the search.`,
        })
      : '',
  );

  if (patients.length === 0) {
    treeEmpty.hidden = false;
    treeEmpty.textContent = `Nothing in the archive matches “${term}” by name or ID.`;
    return;
  }
  focusNode(patients[0], false);
}

/**
 * Group studies into patients by PatientID, or by name where a study has no
 * ID. One ID under several names is kept as one patient and flagged — a
 * data-quality finding the tree should not hide.
 */
function groupPatients(studies) {
  const byKey = new Map();
  for (const study of studies) {
    const id = first(study.data, TAG.PatientID);
    const name = first(study.data, TAG.PatientName);
    const key = id ? `id:${id}` : `name:${name}`;
    if (!byKey.has(key)) {
      const data = {};
      for (const tag of PATIENT_TAGS) if (study.data[tag]) data[tag] = study.data[tag];
      const patient = makeNode('patient', null, data, searchRequests);
      patient.names = new Set();
      patient.children = [];
      patient.state = 'loaded';
      byKey.set(key, patient);
    }
    const patient = byKey.get(key);
    patient.names.add(name);
    patient.children.push(makeNode('study', patient, study.data, study.requests));
  }

  const patients = [...byKey.values()];
  for (const patient of patients) {
    patient.children.sort((a, b) =>
      first(b.data, TAG.StudyDate).localeCompare(first(a.data, TAG.StudyDate)));
  }
  patients.sort((a, b) =>
    personName(first(a.data, TAG.PatientName)).localeCompare(personName(first(b.data, TAG.PatientName)))
    || first(a.data, TAG.PatientID).localeCompare(first(b.data, TAG.PatientID)));
  return patients;
}

// ── Tree rendering ────────────────────────────────────────────────────────

export function cells(node) {
  const d = node.data;
  switch (node.kind) {
    case 'patient': {
      const id = first(d, TAG.PatientID);
      const names = [...node.names];
      return [
        el('span', { class: 'cell main', text: personName(first(d, TAG.PatientName)) }),
        el('span', { class: 'cell mono muted', text: id ? `ID ${id}` : 'no ID' }),
        names.length > 1
          ? el('span', {
              class: 'badge',
              title: `This ID carries ${names.length} names:\n${names.map(personName).join('\n')}`,
              text: `${names.length} names`,
            })
          : null,
        el('span', { class: 'cell count', text: plural(node.children.length, 'study', 'studies') }),
        sizeCell(node),
      ];
    }
    case 'study': {
      const series = first(d, TAG.NumberOfStudyRelatedSeries);
      const instances = first(d, TAG.NumberOfStudyRelatedInstances);
      const count = [series && plural(+series, 'series', 'series'), instances && `${instances} inst`]
        .filter(Boolean).join(' · ');
      return [
        el('span', { class: 'cell mono', text: date(first(d, TAG.StudyDate)) || 'no date' }),
        el('span', { class: 'cell muted', text: values(d, TAG.ModalitiesInStudy).join(', ') }),
        el('span', { class: 'cell grow', text: first(d, TAG.StudyDescription) || '(no description)' }),
        count ? el('span', { class: 'cell count', text: count }) : null,
        sizeCell(node),
      ];
    }
    case 'series': {
      const instances = first(d, TAG.NumberOfSeriesRelatedInstances);
      return [
        el('span', { class: 'cell mono', text: `#${first(d, TAG.SeriesNumber) || '?'}` }),
        el('span', { class: 'cell muted', text: first(d, TAG.Modality) }),
        el('span', { class: 'cell grow', text: first(d, TAG.SeriesDescription) || '(no description)' }),
        instances ? el('span', { class: 'cell count', text: `${instances} inst` }) : null,
        sizeCell(node),
      ];
    }
    default: {
      const name = el('span', { class: 'cell', text: '' });
      sopClassName(first(d, TAG.SOPClassUID)).then((n) => {
        name.textContent = n || first(d, TAG.SOPClassUID);
      });
      return [
        el('span', { class: 'cell mono', text: `#${first(d, TAG.InstanceNumber) || '?'}` }),
        name,
        el('span', { class: 'cell grow mono muted', text: first(d, TAG.SOPInstanceUID) }),
        sizeCell(node),
      ];
    }
  }
}

// ── Sizes on disk ─────────────────────────────────────────────────────────

const UID_TAG = { study: TAG.StudyInstanceUID, series: TAG.SeriesInstanceUID, instance: TAG.SOPInstanceUID };

/** Bytes on disk, or undefined while unknown. A patient is its studies. */
export function sizeOf(node) {
  if (node.kind !== 'patient') return node.size;
  let total = 0;
  for (const child of node.children) {
    if (child.size === undefined) return undefined;
    total += child.size;
  }
  return total;
}

function sizeCell(node) {
  const size = sizeOf(node);
  return el('span', {
    class: 'cell size',
    title: size === undefined ? null : `${size.toLocaleString()} bytes on disk`,
    text: size === undefined ? '' : bytes(size),
  });
}

function refreshSize(node) {
  const cell = node.li && node.li.querySelector(':scope > .row > .size');
  if (cell) cell.replaceWith(sizeCell(node));
}

/**
 * Ask the gateway for the bytes on disk of these nodes, all of one level,
 * and show them. Best-effort: a failure leaves the sizes blank.
 */
export async function loadSizes(nodes) {
  if (nodes.length === 0) return;
  const gen = generation;
  const kind = nodes[0].kind;
  let sizes;
  try {
    const res = await fetch('api/sizes', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ level: kind, uids: nodes.map((n) => first(n.data, UID_TAG[kind])) }),
    });
    if (!res.ok) return;
    sizes = (await res.json()).sizes || {};
  } catch {
    return;
  }
  if (gen !== generation) return;
  const parents = new Set();
  for (const node of nodes) {
    const size = sizes[first(node.data, UID_TAG[kind])];
    if (size === undefined) continue;
    node.size = size;
    refreshSize(node);
    if (node.parent && node.parent.kind === 'patient') parents.add(node.parent);
  }
  for (const patient of parents) refreshSize(patient);
}

function renderNode(node) {
  const toggle = el('span', { class: 'toggle', 'aria-hidden': 'true' });
  // Pointer only: on a keyboard Space ticks, and the item carries aria-checked.
  const check = el('input', {
    type: 'checkbox', class: 'tick', tabindex: '-1', 'aria-hidden': 'true',
    title: 'Tick to send or delete together with other entries',
  });
  const row = el('div', { class: 'row' }, check, toggle, cells(node));
  row.style.setProperty('--depth', node.depth);

  const li = el('li', { role: 'treeitem', tabindex: '-1', 'aria-level': String(node.depth + 1) }, row);
  node.li = li;
  nodeOf.set(li, node);

  // The checkbox never takes the focus: it stays on the item, where Space
  // ticks — a focused checkbox would toggle a second time.
  check.addEventListener('mousedown', (e) => e.preventDefault());
  // Shift-click ticks a range; it should not select the rows' text too.
  row.addEventListener('mousedown', (e) => {
    if (e.shiftKey) e.preventDefault();
  });
  check.addEventListener('click', (e) => {
    e.stopPropagation();
    if (e.shiftKey) tickRange(node);
    else tick(node, check.checked);
    basketChanged();
  });
  row.addEventListener('click', (e) => {
    if (e.ctrlKey || e.metaKey || e.shiftKey) {
      if (e.shiftKey) tickRange(node);
      else tick(node, !isTicked(node));
      basketChanged();
      focusNode(node);
      return;
    }
    focusNode(node);
    if (e.target === toggle) toggleNode(node);
  });
  row.addEventListener('dblclick', (e) => {
    if (e.target === toggle || e.target === check || e.ctrlKey || e.metaKey || e.shiftKey) return;
    if (node.kind === 'instance') showDump(node);
    else toggleNode(node);
  });

  updateNode(node);
  updateCheck(node);
  return li;
}

/** Bring a node's marker, ARIA state and children in line with its model. */
function updateNode(node) {
  const li = node.li;
  if (!li) return;
  const toggle = li.querySelector(':scope > .row > .toggle');

  li.classList.toggle('stale', node.state === 'stale');
  if (expandable(node)) {
    li.setAttribute('aria-expanded', String(node.expanded));
    li.removeAttribute('aria-disabled');
  } else {
    li.removeAttribute('aria-expanded');
  }

  if (node.state === 'loading') {
    toggle.replaceChildren(el('span', { class: 'spinner' }));
    toggle.classList.remove('leaf');
  } else if (node.kind === 'instance') {
    toggle.textContent = '';
    toggle.classList.add('leaf');
  } else if (node.state === 'stale') {
    toggle.textContent = '×';
    toggle.classList.add('leaf');
    li.setAttribute('aria-disabled', 'true');
    if (!li.querySelector(':scope > .row > .note')) {
      li.querySelector(':scope > .row').append(
        el('span', { class: 'note', text: 'no longer in the archive' }));
    }
  } else {
    toggle.textContent = node.expanded ? '[−]' : '[+]';
    toggle.classList.remove('leaf');
  }

  let group = li.querySelector(':scope > ul');
  if (node.expanded && node.children) {
    if (!group) {
      group = el('ul', { role: 'group' });
      li.append(group);
    }
    group.replaceChildren(...node.children.map((child) => child.li || renderNode(child)));
    if (node.more) {
      const more = el('button', { type: 'button', class: 'small', text: 'Load more' });
      more.addEventListener('click', () => load(node, true));
      const msg = el('li', { class: 'message-row', role: 'none' },
        `${plural(node.children.length, node.children[0]?.kind === 'series' ? 'series' : 'instance',
          node.children[0]?.kind === 'series' ? 'series' : 'instances')} shown, more in the archive.`,
        more);
      msg.style.setProperty('--depth', node.depth + 1);
      group.append(msg);
    }
    group.hidden = false;
  } else if (group) {
    group.hidden = true;
  }

  const oldError = li.querySelector(':scope > .message-row.error');
  if (oldError) oldError.remove();
  if (node.state === 'error') {
    const retry = el('button', { type: 'button', class: 'small', text: 'Retry' });
    retry.addEventListener('click', () => load(node));
    const msg = el('div', { class: 'message-row error' }, node.error, retry);
    msg.style.setProperty('--depth', node.depth + 1);
    li.querySelector(':scope > .row').after(msg);
  }
}

function toggleNode(node) {
  if (!expandable(node) || node.state === 'loading') return;
  if (node.expanded) {
    node.expanded = false;
    updateNode(node);
    return;
  }
  if (node.children) {
    node.expanded = true;
    updateNode(node);
    return;
  }
  load(node);
}

/**
 * Query a study's series or a series' instances. With `more`, fetch the next
 * page after those already loaded.
 */
export async function load(node, more = false) {
  const gen = generation;
  const req = childRequest(node);
  const offset = more && node.children ? node.children.length : 0;
  node.state = 'loading';
  updateNode(node);

  let result;
  try {
    result = await qido(req, { limit: String(CHILD_LIMIT), offset: String(offset) });
  } catch (e) {
    if (gen !== generation) return;
    node.state = 'error';
    node.error = `Query failed: ${e.message}`;
    updateNode(node);
    return;
  }
  if (gen !== generation) return;

  if (!more && result.items.length === 0) {
    markStale(node);
    return;
  }

  const kind = node.kind === 'study' ? 'series' : 'instance';
  const children = result.items.map((obj) => makeNode(kind, node, obj, [req]));
  node.children = more ? node.children.concat(children) : children;
  node.more = result.truncated;
  sortChildren(node);
  node.state = 'loaded';
  node.expanded = true;
  updateNode(node);
  loadSizes(children);
  if (focused && isWithin(focused, node)) renderDetail();
}

/**
 * An expanded study or series without children has been removed since the
 * search listed it: the archive keeps no study or series records, only
 * instances, so an empty one cannot exist.
 */
function markStale(node) {
  node.state = 'stale';
  node.expanded = false;
  node.children = null;
  updateNode(node);
  untickGone(node);
  basketChanged();
  const again = el('button', { type: 'button', class: 'small', text: 'Search again' });
  again.addEventListener('click', () => submit());
  setStatus(
    el('span', {
      class: 'warn',
      text: `This ${node.kind} is no longer in the archive — it was removed after the search. `,
    }),
    again,
  );
  if (focused === node) renderDetail();
}

function isWithin(node, ancestor) {
  for (let n = node; n; n = n.parent) if (n === ancestor) return true;
  return false;
}

// ── Selection and keyboard ────────────────────────────────────────────────

export function focusNode(node, focus = true) {
  if (focused && focused.li) {
    focused.li.setAttribute('tabindex', '-1');
    focused.li.removeAttribute('aria-selected');
  }
  focused = node;
  node.li.setAttribute('tabindex', '0');
  node.li.setAttribute('aria-selected', 'true');
  if (focus) node.li.focus();
  renderDetail();
  updateSendBar();
}

export function visibleItems() {
  return [...tree.querySelectorAll('[role="treeitem"]')].filter((li) => li.offsetParent !== null);
}

tree.addEventListener('keydown', (e) => {
  const node = focused;
  if (!node) return;
  const items = visibleItems();
  const index = items.indexOf(node.li);
  const go = (li) => li && focusNode(nodeOf.get(li));

  switch (e.key) {
    case 'ArrowDown': go(items[index + 1]); break;
    case 'ArrowUp': go(items[index - 1]); break;
    case 'Home': go(items[0]); break;
    case 'End': go(items[items.length - 1]); break;
    case 'ArrowRight':
      if (expandable(node) && !node.expanded) toggleNode(node);
      else if (node.expanded && node.children?.length) focusNode(node.children[0]);
      break;
    case 'ArrowLeft':
      if (node.expanded) toggleNode(node);
      else if (node.parent) focusNode(node.parent);
      break;
    case 'Enter':
      if (node.kind === 'instance') showDump(node);
      else toggleNode(node);
      break;
    case ' ':
      tick(node, !isTicked(node));
      basketChanged();
      break;
    case 'a':
    case 'A':
      // Every visible row of the focused row's level.
      if (!(e.ctrlKey || e.metaKey)) return;
      for (const li of items) {
        const n = nodeOf.get(li);
        if (n.kind === node.kind) tick(n, true);
      }
      basketChanged();
      break;
    default:
      return;
  }
  e.preventDefault();
});

export function clearSelection() {
  focused = null;
  renderDetail();
  updateSendBar();
}

export function submit() {
  const term = input.value.trim();
  if (!term) {
    input.focus();
    return;
  }
  // The search is kept in the address, so a reload or a shared link repeats it.
  const url = new URL(location.href);
  url.searchParams.set('q', term);
  history.replaceState(null, '', url);
  runSearch(term);
}
