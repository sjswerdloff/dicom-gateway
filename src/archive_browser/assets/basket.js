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
 * The basket: ticked patients, studies, series and instances, and its dialog.
 */

import { TAG, el, first, personName, plural, tree } from './common.js';
import { focused, nodeOf, visibleItems } from './tree.js';
import { describe, sendItems, updateSendBar } from './send.js';

// ── Basket ────────────────────────────────────────────────────────────────
//
// The ticked entries (plan 46), apart from the focused one. Keyed by scope,
// so a node of a later search matches an entry ticked in an earlier one, and
// a new search keeps them: "unrelated studies" usually means several
// patients, and so several searches. Page memory only — it holds patient
// data — so a reload empties it.

/** Most scopes one send or delete may name; the server checks it again. */
export const MAX_ITEMS = 1000;
/** key → { key, kind, node, patientKey, label } */
export const basket = new Map();
/** The row a Shift-click ticks a range from. */
let anchor = null;

export const basketControls = document.getElementById('basket-controls');
export const basketLimit = document.getElementById('basket-limit');
const basketDialog = document.getElementById('basket-dialog');
const basketSummary = document.getElementById('basket-summary');
const basketList = document.getElementById('basket-list');

function patientOf(node) {
  let n = node;
  while (n.parent) n = n.parent;
  return n;
}

/** The scope a node stands for, the same whichever search listed it. */
export function scopeKey(node) {
  const d = node.data;
  switch (node.kind) {
    case 'patient': {
      const id = first(d, TAG.PatientID);
      return id ? `patient:${id}` : `patient-name:${first(d, TAG.PatientName)}`;
    }
    case 'study': return first(d, TAG.StudyInstanceUID);
    case 'series': return `${scopeKey(node.parent)}/${first(d, TAG.SeriesInstanceUID)}`;
    default: return `${scopeKey(node.parent)}/${first(d, TAG.SOPInstanceUID)}`;
  }
}

export function isTicked(node) {
  return basket.has(scopeKey(node));
}

/** Whether a ticked ancestor already covers this node. */
function covered(node) {
  for (let n = node.parent; n; n = n.parent) if (basket.has(scopeKey(n))) return true;
  return false;
}

/** Whether a basket entry lies below the scope `key` of a `kind` node. */
function below(entry, key, kind) {
  if (entry.key === key) return false;
  return kind === 'patient' ? entry.patientKey === key : entry.key.startsWith(`${key}/`);
}

/**
 * Tick or untick one node. An ancestor covers its descendants: ticking it
 * drops the ticked ones below it, and a covered node cannot be ticked.
 */
export function tick(node, on) {
  if (node.state === 'stale' || covered(node)) return;
  const key = scopeKey(node);
  if (!on) {
    basket.delete(key);
    return;
  }
  for (const entry of [...basket.values()]) if (below(entry, key, node.kind)) basket.delete(entry.key);
  const patient = patientOf(node);
  basket.set(key, {
    key,
    kind: node.kind,
    node,
    patientKey: scopeKey(patient),
    label: node === patient
      ? `${describe(node)}, ID ${first(node.data, TAG.PatientID) || 'none'}`
      : `${describe(node)} · ${personName(first(patient.data, TAG.PatientName))}`,
  });
  anchor = node;
}

/** Tick every visible row from the anchor to `node`. */
export function tickRange(node) {
  const items = visibleItems();
  const from = anchor && anchor.li ? items.indexOf(anchor.li) : -1;
  const to = items.indexOf(node.li);
  if (from < 0 || to < 0) {
    tick(node, true);
    return;
  }
  const keep = anchor;
  for (const li of items.slice(Math.min(from, to), Math.max(from, to) + 1)) tick(nodeOf.get(li), true);
  anchor = keep;
}

/** Drop a scope and everything ticked below it — it is gone. */
export function untickGone(node) {
  const key = scopeKey(node);
  for (const entry of [...basket.values()]) {
    if (entry.key === key || below(entry, key, node.kind)) basket.delete(entry.key);
  }
}

export function basketChanged() {
  for (const li of tree.querySelectorAll('[role="treeitem"]')) updateCheck(nodeOf.get(li));
  updateSendBar();
  if (basketDialog.open) renderBasketList();
}

export function updateCheck(node) {
  const box = node.li && node.li.querySelector(':scope > .row > .tick');
  if (!box) return;
  const cover = covered(node);
  const on = cover || isTicked(node);
  box.checked = on;
  box.disabled = cover || node.state === 'stale';
  node.li.setAttribute('aria-checked', String(on));
  node.li.classList.toggle('ticked', on && !cover);
  node.li.classList.toggle('covered', cover);
}

/** A scope as one string: `study`, `study/series` or `study/series/sop`. */
function itemKey(item) {
  return [item.study, item.series, item.instance].filter(Boolean).join('/');
}

/**
 * Name each scope once and drop those another covers — a study covers its
 * series and instances, a series its instances — so a send does not deliver
 * twice, nor a delete report its second naming as gone. Takes and gives
 * `{ item, entries }`: the entries a kept scope stands for.
 */
export function dedupe(pairs) {
  const depth = (p) => itemKey(p.item).split('/').length;
  const kept = new Map();
  for (const { item, entry } of [...pairs].sort((a, b) => depth(a) - depth(b))) {
    const parts = itemKey(item).split('/');
    let owner = null;
    for (let n = 1; n <= parts.length && !owner; n += 1) owner = kept.get(parts.slice(0, n).join('/'));
    if (owner) owner.entries.add(entry);
    else kept.set(itemKey(item), { item, entries: new Set([entry]) });
  }
  return [...kept.values()];
}

/** The basket's scopes; a patient is the studies shown under it. */
export function basketItems() {
  return dedupe([...basket.values()].flatMap((entry) =>
    sendItems(entry.node).map((item) => ({ item, entry }))));
}

export function countKinds(entries) {
  const n = { patient: 0, study: 0, series: 0, instance: 0 };
  for (const entry of entries) n[entry.kind] += 1;
  return [
    n.patient && plural(n.patient, 'patient'),
    n.study && plural(n.study, 'study', 'studies'),
    n.series && plural(n.series, 'series', 'series'),
    n.instance && plural(n.instance, 'instance'),
  ].filter(Boolean).join(', ');
}

export function countItems(pairs) {
  const n = { study: 0, series: 0, instance: 0 };
  for (const { item } of pairs) n[item.instance ? 'instance' : item.series ? 'series' : 'study'] += 1;
  return [
    n.study && plural(n.study, 'study', 'studies'),
    n.series && plural(n.series, 'series', 'series'),
    n.instance && plural(n.instance, 'instance'),
  ].filter(Boolean).join(', ');
}

/** "3 studies, 1 series (2 patients)". */
export function describeBasket() {
  const entries = [...basket.values()];
  const what = countKinds(entries);
  const patients = new Set(entries.map((e) => e.patientKey)).size;
  return patients > 1 && entries.some((e) => e.kind !== 'patient')
    ? `${what} (${plural(patients, 'patient')})`
    : what;
}

function renderBasketList() {
  basketSummary.textContent = basket.size
    ? `${describeBasket()} — ${countItems(basketItems())} to send.`
    : 'Nothing is ticked.';
  basketList.replaceChildren(...[...basket.values()].map((entry) => {
    const remove = el('button', {
      type: 'button', class: 'small', text: 'Remove', 'aria-label': `Remove ${entry.label}`,
    });
    remove.addEventListener('click', () => {
      basket.delete(entry.key);
      basketChanged();
      (basketList.querySelector('button') || document.getElementById('basket-close')).focus();
    });
    return el('li', {}, el('span', { class: 'entry-label', text: entry.label }), remove);
  }));
}

function clearBasket() {
  basket.clear();
  anchor = null;
  basketChanged();
}

document.getElementById('basket-show').addEventListener('click', () => {
  renderBasketList();
  basketDialog.showModal();
});
document.getElementById('basket-clear').addEventListener('click', clearBasket);
document.getElementById('basket-dialog-clear').addEventListener('click', () => {
  clearBasket();
  basketDialog.close();
});
document.getElementById('basket-close').addEventListener('click', () => basketDialog.close());
basketDialog.addEventListener('click', (e) => {
  if (e.target === basketDialog) basketDialog.close();
});
basketDialog.addEventListener('close', () => {
  if (focused && focused.li) focused.li.focus();
});
