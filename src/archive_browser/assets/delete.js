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
 * Deleting the selection or the basket from the archive.
 */

import {
  BASE, TAG, bytes, el, first, personName, plural, qido, request, setStatus, tree,
  treeEmpty
} from './common.js';
import {
  cells, clearSelection, focusNode, focused, loadSizes, nodeOf, sizeOf
} from './tree.js';
import {
  MAX_ITEMS, basket, basketChanged, countItems, countKinds, dedupe, scopeKey
} from './basket.js';
import { describe, sendItems, updateSendBar } from './send.js';

// ── Delete ────────────────────────────────────────────────────────────────
//
// Removes the selected entry's files from the archive, as the non-standard
// DICOMweb DELETE does, and only where [archive] allow_delete permits it.

export const deleteButton = document.getElementById('delete-button');
const allowDelete = document.querySelector('meta[name="allow-delete"]')?.content === 'true';
deleteButton.hidden = !allowDelete;

/**
 * A patient is every study stored under its ID — not only the ones this
 * search happened to find by name — so they are asked for afresh. A
 * patient without an ID, or one whose ID QIDO would read as a pattern, is
 * the studies shown.
 */
async function patientStudies(node) {
  const id = first(node.data, TAG.PatientID);
  if (!id || /[*?\\]/.test(id)) return sendItems(node);
  const { items } = await qido(request(`${BASE}/studies`, {}, { PatientID: id, limit: '2000' }));
  return items
    .filter((obj) => first(obj, TAG.PatientID) === id)
    .map((obj) => ({ study: first(obj, TAG.StudyInstanceUID) }));
}

const confirmDialog = document.getElementById('confirm-dialog');
const confirmSummary = document.getElementById('confirm-summary');
const confirmList = document.getElementById('confirm-list');

/** Ask before deleting, listing what goes; resolves to the answer. */
function confirmDelete(summary, labels) {
  confirmSummary.textContent = summary;
  confirmList.replaceChildren(...labels.map((text) => el('li', { text })));
  confirmDialog.returnValue = '';
  confirmDialog.showModal();
  return new Promise((resolve) => {
    confirmDialog.addEventListener('close', () => {
      const yes = confirmDialog.returnValue === 'delete';
      if (!yes && focused && focused.li) focused.li.focus();
      resolve(yes);
    }, { once: true });
  });
}

deleteButton.addEventListener('click', async () => {
  if (!allowDelete) return;
  // The basket when anything is ticked, otherwise the focused entry.
  const entries = basket.size
    ? [...basket.values()]
    : focused ? [{ key: scopeKey(focused), kind: focused.kind, node: focused, label: describe(focused) }] : [];
  if (!entries.length) return;

  let lists;
  let pairs;
  try {
    lists = await Promise.all(entries.map((entry) =>
      (entry.kind === 'patient' ? patientStudies(entry.node) : sendItems(entry.node))));
    pairs = dedupe(entries.flatMap((entry, i) => lists[i].map((item) => ({ item, entry }))));
  } catch (e) {
    setStatus(el('span', { class: 'error', text: `Delete not started: ${e.message}` }));
    return;
  }
  if (!pairs.length) return;
  if (pairs.length > MAX_ITEMS) {
    setStatus(el('span', { class: 'error',
      text: `Delete not started: ${pairs.length} entries, at most ${MAX_ITEMS} at once — narrow the selection.` }));
    return;
  }

  const labels = entries.map((entry, i) => (entry.kind === 'patient'
    ? `patient ${personName(first(entry.node.data, TAG.PatientName))}`
      + ` (ID ${first(entry.node.data, TAG.PatientID) || 'none'}) — ${plural(lists[i].length, 'study', 'studies')}`
    : entry.label));
  // Sizes only where every entry's is known, and a patient's covers all it deletes.
  const sizes = entries.map((entry, i) => (entry.kind === 'patient'
    && lists[i].length !== entry.node.children.length ? undefined : sizeOf(entry.node)));
  const size = sizes.every((n) => n !== undefined) ? ` · ${bytes(sizes.reduce((a, b) => a + b, 0))}` : '';
  const what = entries.length === 1 ? labels[0] : countKinds(entries);
  const summary = entries.length === 1
    ? `${countItems(pairs)}${size}`
    : `${what} — ${countItems(pairs)} in all${size}`;
  if (!await confirmDelete(summary, labels)) return;

  deleteButton.disabled = true;
  setStatus(el('span', { class: 'spinner' }), ` Deleting ${what}…`);
  let answer;
  try {
    const res = await fetch('api/delete', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ items: pairs.map((p) => p.item) }),
    });
    answer = await res.json().catch(() => ({}));
    // A 500 where every entry failed still carries the per-entry results.
    if (!res.ok && !Array.isArray(answer.results)) throw new Error(answer.error || `${res.status} ${res.statusText}`);
  } catch (e) {
    setStatus(el('span', { class: 'error', text: `Delete failed: ${e.message}` }));
    updateSendBar();
    return;
  }

  // An entry is gone unless one of the scopes it stands for failed.
  const kept = new Set();
  for (const result of answer.results) {
    if (result.outcome === 'failed') for (const entry of pairs[result.index].entries) kept.add(entry);
  }
  for (const entry of entries) {
    if (kept.has(entry)) continue;
    basket.delete(entry.key);
    const node = findNode(entry.key);
    if (node) removeNode(node, false);
  }
  refocus();
  basketChanged();

  const gone = answer.not_found.length
    ? ` ${plural(answer.not_found.length, 'entry', 'entries')} had already been removed.`
    : '';
  const failed = answer.failed.length
    ? el('span', { class: 'error', text: ` Failed: ${answer.failed.map((f) => `${f.scope} (${f.error})`).join('; ')}`
        + (basket.size ? ' — still ticked.' : '.') })
    : '';
  setStatus(`Deleted ${what}: ${plural(answer.deleted, 'instance')} removed.${gone}`, failed);
});

/** The node of the current tree that stands for a scope, if shown. */
function findNode(key) {
  for (const li of tree.querySelectorAll('[role="treeitem"]')) {
    const node = nodeOf.get(li);
    if (scopeKey(node) === key) return node;
  }
  return null;
}

/** After removals: focus what is left nearest the focused node. */
function refocus() {
  let n = focused;
  while (n && !(n.li && n.li.isConnected)) n = n.parent;
  if (n) {
    focusNode(n);
    return;
  }
  const top = tree.querySelector(':scope > [role="treeitem"]');
  if (top) {
    focusNode(nodeOf.get(top));
  } else {
    clearSelection();
    treeEmpty.hidden = false;
    treeEmpty.textContent = 'Nothing left from this search.';
  }
}

/**
 * Take a deleted node out of the tree. A parent left without children goes
 * too — the archive holds no empty study or series — unless the server has
 * more children of it than were loaded. Counts on the way up are dropped
 * rather than shown wrong. A batch passes `refocus = false` and moves the
 * focus once at the end.
 */
function removeNode(node, refocusAfter = true) {
  const parent = node.parent;
  node.li.remove();
  if (!parent) {
    if (refocusAfter) refocus();
    return;
  }
  parent.children = parent.children.filter((c) => c !== node);
  if (parent.children.length === 0 && !parent.more) {
    removeNode(parent, refocusAfter);
    return;
  }
  for (let n = parent; n; n = n.parent) {
    for (const kw of ['NumberOfStudyRelatedSeries', 'NumberOfStudyRelatedInstances',
      'NumberOfSeriesRelatedInstances']) {
      delete n.data[TAG[kw]];
    }
    delete n.size;
    refreshRow(n);
    if (n.kind !== 'patient') loadSizes([n]);
  }
  if (refocusAfter) focusNode(parent);
}

function refreshRow(node) {
  const row = node.li.querySelector(':scope > .row');
  const keep = [...row.querySelectorAll(':scope > .tick, :scope > .toggle')];
  row.replaceChildren(...keep, ...cells(node).filter(Boolean));
}
