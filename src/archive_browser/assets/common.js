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
 * Shared by every part of the page: limits, reading DICOM JSON, DOM helpers
 * and the page's fixed elements, and QIDO-RS requests.
 */

export const BASE = 'dicomweb';
/** Matches one study search returns; the server caps it again. */
export const STUDY_LIMIT = 500;
/** Series or instances fetched per page; a bigger series offers "load more". */
export const CHILD_LIMIT = 1000;

// ── DICOM JSON ────────────────────────────────────────────────────────────

/** Keywords of the attributes the archive returns. */
export const KEYWORDS = {
  '00080005': 'SpecificCharacterSet',
  '00080016': 'SOPClassUID',
  '00080018': 'SOPInstanceUID',
  '00080020': 'StudyDate',
  '00080021': 'SeriesDate',
  '00080030': 'StudyTime',
  '00080031': 'SeriesTime',
  '00080050': 'AccessionNumber',
  '00080052': 'QueryRetrieveLevel',
  '00080056': 'InstanceAvailability',
  '00080060': 'Modality',
  '00080061': 'ModalitiesInStudy',
  '00080090': 'ReferringPhysicianName',
  '00081030': 'StudyDescription',
  '0008103E': 'SeriesDescription',
  '00081190': 'RetrieveURL',
  '00100010': 'PatientName',
  '00100020': 'PatientID',
  '00100030': 'PatientBirthDate',
  '00100040': 'PatientSex',
  '00101010': 'PatientAge',
  '0020000D': 'StudyInstanceUID',
  '0020000E': 'SeriesInstanceUID',
  '00200010': 'StudyID',
  '00200011': 'SeriesNumber',
  '00200013': 'InstanceNumber',
  '00201206': 'NumberOfStudyRelatedSeries',
  '00201208': 'NumberOfStudyRelatedInstances',
  '00201209': 'NumberOfSeriesRelatedInstances',
  '00280010': 'Rows',
  '00280011': 'Columns',
  '00280100': 'BitsAllocated',
  '00400244': 'PerformedProcedureStepStartDate',
};
export const TAG = Object.fromEntries(Object.entries(KEYWORDS).map(([tag, kw]) => [kw, tag]));
export const PATIENT_TAGS = ['PatientName', 'PatientID', 'PatientBirthDate', 'PatientSex'].map((k) => TAG[k]);

/** Every value of an attribute, as strings. Person names in Alphabetic form. */
export function values(obj, tag) {
  const element = obj && (obj[tag] || obj[tag.toLowerCase()]);
  if (!element || !Array.isArray(element.Value)) return [];
  return element.Value.map((v) => {
    if (v === null || v === undefined) return '';
    if (typeof v === 'object') return v.Alphabetic ?? JSON.stringify(v);
    return String(v);
  });
}

export function first(obj, tag) {
  return values(obj, tag)[0] ?? '';
}

/** `DOE^JANE^^DR` → `DOE, JANE DR`. */
export function personName(value) {
  const [family = '', given = '', middle = '', prefix = '', suffix = ''] = value.split('^');
  const rest = [prefix, given, middle, suffix].filter(Boolean).join(' ');
  return [family, rest].filter(Boolean).join(', ') || '(no name)';
}

export function date(value) {
  return /^\d{8}$/.test(value) ? `${value.slice(0, 4)}-${value.slice(4, 6)}-${value.slice(6)}` : value;
}

/** Numeric sort key; a missing or non-numeric value sorts last. */
export function number(value) {
  const n = Number.parseFloat(value);
  return Number.isFinite(n) ? n : Number.POSITIVE_INFINITY;
}

export function plural(n, one, many = `${one}s`) {
  return `${n} ${n === 1 ? one : many}`;
}

/** A byte count as a file manager shows it: decimal units, three digits. */
export function bytes(n) {
  if (n < 1000) return `${n} B`;
  const units = ['kB', 'MB', 'GB', 'TB'];
  let v = n;
  let i = -1;
  do { v /= 1000; i += 1; } while (v >= 1000 && i < units.length - 1);
  return `${v.toFixed(v < 10 ? 1 : 0)} ${units[i]}`;
}

// ── DOM ───────────────────────────────────────────────────────────────────

/** Build an element. Children are nodes or strings; strings become text. */
export function el(name, attrs = {}, ...children) {
  const node = document.createElement(name);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === undefined || value === null || value === false) continue;
    if (key === 'class') node.className = value;
    else if (key === 'text') node.textContent = value;
    else node.setAttribute(key, value === true ? '' : value);
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

export const tree = document.getElementById('tree');
export const treeEmpty = document.getElementById('tree-empty');
export const detail = document.getElementById('detail');
const status = document.getElementById('status');
export const form = document.getElementById('search-form');
export const input = document.getElementById('term');

// The query details start folded away; the menu button opens them beside
// the tree (below it on a narrow window).
const layout = document.getElementById('layout');
const detailsToggle = document.getElementById('details-toggle');
detailsToggle.addEventListener('click', () => {
  const open = detailsToggle.getAttribute('aria-expanded') !== 'true';
  detailsToggle.setAttribute('aria-expanded', String(open));
  detail.hidden = !open;
  layout.classList.toggle('details-open', open);
});

export function setStatus(...parts) {
  status.replaceChildren(...parts);
}

// ── QIDO-RS ───────────────────────────────────────────────────────────────

/**
 * One QIDO-RS request, as the detail pane shows it: the path, the keys the
 * path carries, and the query parameters.
 */
export function request(path, pathKeys, params) {
  return { path, pathKeys, params };
}

export function requestUrl(req, extra = {}) {
  const params = new URLSearchParams({ ...req.params, ...extra });
  const query = params.toString();
  return query ? `${req.path}?${query}` : req.path;
}

export async function qido(req, extra = {}) {
  const res = await fetch(requestUrl(req, extra), {
    headers: { Accept: 'application/dicom+json' },
  });
  if (!res.ok) {
    const body = (await res.text()).trim().slice(0, 300);
    throw new Error(`${res.status} ${res.statusText}${body ? ` — ${body}` : ''}`);
  }
  const items = await res.json();
  return {
    items: Array.isArray(items) ? items : [],
    // PS3.18 §8.3.4.4: the server says so when `limit` cut the matches.
    truncated: res.headers.has('Warning'),
  };
}

const sopClassNames = new Map();

/** Standard name of a SOP class, looked up once per UID. */
export function sopClassName(uid) {
  if (!uid) return Promise.resolve('');
  if (!sopClassNames.has(uid)) {
    sopClassNames.set(
      uid,
      fetch(`api/sop-class?uid=${encodeURIComponent(uid)}`)
        .then((res) => (res.ok ? res.json() : { name: '' }))
        .then((answer) => answer.name || '')
        .catch(() => ''),
    );
  }
  return sopClassNames.get(uid);
}
