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
 * The WADO-RS URL of the selection, to copy.
 */

import { focused } from './tree.js';
import { describe, sendItems } from './send.js';

// ── Create URL ────────────────────────────────────────────────────────────
//
// The WADO-RS URL of the selected study, series or instance on this
// gateway's DICOMweb frontend. A patient has none: WADO-RS starts at studies.

const urlButton = document.getElementById('url-button');
const urlDialog = document.getElementById('url-dialog');
const urlWhat = document.getElementById('url-what');
const urlText = document.getElementById('url-text');
const urlCopy = document.getElementById('url-copy');
const urlNote = document.getElementById('url-note');
const wado = (() => {
  try {
    return JSON.parse(document.querySelector('meta[name="wado"]')?.content || 'null');
  } catch {
    return null;
  }
})();

if (!wado) {
  urlButton.title = 'This gateway serves no WADO-RS: it has no DICOMweb frontend, or WADO is switched off.';
}

export function updateUrlButton() {
  urlButton.disabled = !wado || !focused || focused.kind === 'patient' || sendItems(focused).length === 0;
}

function wadoUrl(node) {
  const [item] = sendItems(node);
  // A frontend on every interface is reached by the name this page was.
  const host = wado.host ?? (location.hostname.includes(':') ? `[${location.hostname}]` : location.hostname);
  let path = `${wado.path}/studies/${encodeURIComponent(item.study)}`;
  if (item.series) path += `/series/${encodeURIComponent(item.series)}`;
  if (item.instance) path += `/instances/${encodeURIComponent(item.instance)}`;
  return `${wado.scheme}://${host}:${wado.port}${path}`;
}

urlButton.addEventListener('click', () => {
  if (urlButton.disabled) return;
  urlText.value = wadoUrl(focused);
  urlWhat.textContent = describe(focused);
  urlNote.textContent = wado.auth
    ? 'The DICOMweb frontend requires a bearer token (Authorization: Bearer …) for this URL.'
    : '';
  urlCopy.textContent = 'Copy';
  urlDialog.showModal();
  urlText.select();
});

urlCopy.addEventListener('click', async () => {
  urlText.select();
  try {
    await navigator.clipboard.writeText(urlText.value);
    urlCopy.textContent = 'Copied';
  } catch {
    // No clipboard API (not a secure context): the older command still works.
    urlCopy.textContent = document.execCommand('copy') ? 'Copied' : 'Press Ctrl+C';
  }
});

document.getElementById('url-close').addEventListener('click', () => urlDialog.close());
urlDialog.addEventListener('click', (e) => {
  if (e.target === urlDialog) urlDialog.close();
});
urlDialog.addEventListener('close', () => {
  if (focused && focused.li) focused.li.focus();
});
