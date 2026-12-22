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
 * Sending the selection or the basket to a DICOM or DICOMweb target.
 */

import { TAG, date, el, first, personName, plural } from './common.js';
import { focused } from './tree.js';
import {
  MAX_ITEMS, basket, basketControls, basketItems, basketLimit, describeBasket
} from './basket.js';
import { deleteButton } from './delete.js';
import { updateUrlButton } from './url.js';

// ── Send ──────────────────────────────────────────────────────────────────
//
// The selected entry goes to a typed target: AET@host:port by C-STORE, or a
// DICOMweb service root by STOW-RS. Targets used before are offered in the
// drop-down; they live in this browser only.

const sendForm = document.getElementById('send-form');
const sendWhat = document.getElementById('send-what');
const sendTarget = document.getElementById('send-target');
const sendButton = document.getElementById('send-button');
const sendTargets = document.getElementById('send-targets');
const sends = document.getElementById('sends');
const TARGETS_KEY = 'archive-browser.targets';
const KEPT_TARGETS = 10;
const TARGET_PATTERN = /^(https?:\/\/\S+|[^@\s\\]{1,16}@\S+:\d{1,5})$/i;

function storedTargets() {
  try {
    const list = JSON.parse(localStorage.getItem(TARGETS_KEY) || '[]');
    return Array.isArray(list) ? list.filter((t) => typeof t === 'string') : [];
  } catch {
    return [];
  }
}

function renderTargets() {
  sendTargets.replaceChildren(...storedTargets().map((t) => el('option', { value: t })));
}

function rememberTarget(target) {
  const list = [target, ...storedTargets().filter((t) => t !== target)].slice(0, KEPT_TARGETS);
  try {
    localStorage.setItem(TARGETS_KEY, JSON.stringify(list));
  } catch {
    // Storage refused (private window): the drop-down just stays as it is.
  }
  renderTargets();
}

/** The scopes the selected entry stands for; a patient is its studies. */
export function sendItems(node) {
  if (!node || node.state === 'stale') return [];
  const study = (n) => first(n.data, TAG.StudyInstanceUID);
  switch (node.kind) {
    case 'patient':
      return node.children.filter((c) => c.state !== 'stale').map((c) => ({ study: study(c) }));
    case 'study':
      return [{ study: study(node) }];
    case 'series':
      return [{ study: study(node.parent), series: first(node.data, TAG.SeriesInstanceUID) }];
    default:
      return [{
        study: study(node.parent.parent),
        series: first(node.parent.data, TAG.SeriesInstanceUID),
        instance: first(node.data, TAG.SOPInstanceUID),
      }];
  }
}

export function describe(node) {
  const d = node.data;
  switch (node.kind) {
    case 'patient':
      return `patient ${personName(first(d, TAG.PatientName))} (${plural(sendItems(node).length, 'study', 'studies')})`;
    case 'study':
      return `study ${date(first(d, TAG.StudyDate))} ${first(d, TAG.StudyDescription)}`.trim();
    case 'series':
      return `series #${first(d, TAG.SeriesNumber)} ${first(d, TAG.SeriesDescription)}`.trim();
    default:
      return `instance #${first(d, TAG.InstanceNumber)}`;
  }
}

export function updateSendBar() {
  basketControls.hidden = basket.size === 0;
  if (basket.size) {
    const items = basketItems();
    sendWhat.replaceChildren('Send ', el('b', { text: describeBasket() }), ' to');
    const tooMany = items.length > MAX_ITEMS;
    basketLimit.hidden = !tooMany;
    basketLimit.textContent = tooMany
      ? `${items.length} entries are ticked; at most ${MAX_ITEMS} go at once — narrow the selection.`
      : '';
    sendButton.disabled = items.length === 0 || tooMany;
    deleteButton.disabled = items.length === 0 || tooMany;
    updateUrlButton();
    return;
  }
  basketLimit.hidden = true;
  const items = sendItems(focused);
  if (!focused) {
    sendWhat.textContent = 'Select a patient, study, series or instance to send.';
  } else if (items.length === 0) {
    sendWhat.textContent = `The selected ${focused.kind} is no longer in the archive.`;
  } else {
    sendWhat.replaceChildren('Send ', el('b', { text: describe(focused) }), ' to');
  }
  sendButton.disabled = items.length === 0;
  deleteButton.disabled = items.length === 0;
  updateUrlButton();
}

sendTarget.addEventListener('input', () => sendTarget.removeAttribute('aria-invalid'));

sendForm.addEventListener('submit', async (e) => {
  e.preventDefault();
  const target = sendTarget.value.trim();
  // The basket when anything is ticked, otherwise the focused entry.
  const many = basket.size > 0;
  const items = many ? basketItems().map((p) => p.item) : sendItems(focused);
  if (!items.length || items.length > MAX_ITEMS) return;
  const what = many ? describeBasket() : describe(focused);
  if (!TARGET_PATTERN.test(target)) {
    sendTarget.setAttribute('aria-invalid', 'true');
    sendTarget.focus();
    addSendLine(target || '(no target)', what,
      'Enter AET@host:port for C-STORE or http(s)://host:port/path for STOW-RS.', 'failure');
    return;
  }

  const line = addSendLine(target, what, 'starting…', '');
  let answer;
  try {
    const res = await fetch('api/send', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify({ target, items }),
    });
    answer = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(answer.error || `${res.status} ${res.statusText}`);
  } catch (err) {
    setSendLine(line, target, what, err.message, 'failure');
    return;
  }
  rememberTarget(target);
  pollSend(answer.id, line, target, what);
});

function addSendLine(target, what, text, state) {
  const line = el('li');
  setSendLine(line, target, what, text, state);
  sends.prepend(line);
  while (sends.children.length > 5) sends.lastElementChild.remove();
  return line;
}

function setSendLine(line, target, what, text, state) {
  line.className = state;
  line.replaceChildren(
    `${what} → `,
    el('span', { class: 'target', text: target }),
    ': ',
    el('span', { class: 'outcome', text }));
}

async function pollSend(id, line, target, what) {
  for (;;) {
    let job;
    try {
      const res = await fetch(`api/send/${id}`, { headers: { Accept: 'application/json' } });
      if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
      job = await res.json();
    } catch (err) {
      setSendLine(line, target, what, `lost track of the send: ${err.message}`, 'failure');
      return;
    }

    const counts = [
      `${job.completed} sent`,
      job.failed ? `${job.failed} failed` : '',
      job.warning ? `${job.warning} with warnings` : '',
    ].filter(Boolean).join(', ');
    const gone = job.not_found.length
      ? ` — no longer in the archive: ${job.not_found.join(', ')}`
      : '';

    if (job.state === 'running') {
      setSendLine(line, target, what, `${job.protocol}, ${counts}…`, '');
      await new Promise((r) => setTimeout(r, 500));
      continue;
    }
    const verdict = { success: 'done', warning: 'done with problems', failure: 'failed' }[job.state];
    const reason = job.error ? ` — ${job.error}` : '';
    const hint = job.state === 'failure' && !job.error && !job.not_found.length
      ? ' — see the gateway log for why' : '';
    setSendLine(line, target, what, `${job.protocol} ${verdict}: ${counts}${gone}${reason}${hint}`, job.state);
    return;
  }
}

renderTargets();
