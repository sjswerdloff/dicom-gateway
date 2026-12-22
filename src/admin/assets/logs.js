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
 * The Log tab: the live log and the log files on disk.
 */

import { LEVELS, MAX_LOGS, api, clear, el, fmtTime, state } from './common.js';
import { fmtBytes } from './perf.js';
import { fmtDateTime } from './sop_classes.js';

// ── Log ─────────────────────────────────────────────────────────────────────

function levelAllowed(level) {
  const min = document.getElementById('log-level').value;
  return LEVELS.indexOf(level) >= LEVELS.indexOf(min);
}

export function appendLogs(lines, previousSeq) {
  if (!lines.length) return;

  // The service keeps a bounded ring buffer. A first line further along than
  // the cursor we asked from means the rest was overwritten before we read it,
  // and saying so is better than rendering a history with a silent hole in it.
  const gap = previousSeq > 0 && lines[0].seq > previousSeq + 1
    ? lines[0].seq - previousSeq - 1
    : 0;

  if (gap) state.logs.push({ gap });
  for (const line of lines) state.logs.push(line);
  while (state.logs.length > MAX_LOGS) state.logs.shift();

  const pane = document.getElementById('log');
  const follow = document.getElementById('log-follow').checked;

  if (gap) pane.appendChild(el('div', 'log-gap', `… ${gap} log lines dropped`));
  for (const line of lines) {
    if (!levelAllowed(line.level)) continue;
    pane.appendChild(logLine(line));
  }
  while (pane.childElementCount > MAX_LOGS) pane.removeChild(pane.firstChild);

  if (follow) pane.scrollTop = pane.scrollHeight;
}

function logLine(line) {
  const node = el('div', `log-line ${line.level}`);
  node.appendChild(el('span', 'ts', fmtTime(line.unix_ms)));
  node.appendChild(el('span', 'lvl', line.level.toUpperCase()));
  node.appendChild(el('span', 'msg', line.message));
  return node;
}

export function rerenderLog() {
  const pane = document.getElementById('log');
  clear(pane);
  for (const entry of state.logs) {
    if (entry.gap) {
      pane.appendChild(el('div', 'log-gap', `… ${entry.gap} log lines dropped`));
    } else if (levelAllowed(entry.level)) {
      pane.appendChild(logLine(entry));
    }
  }
  pane.scrollTop = pane.scrollHeight;
}

// ── Log files ───────────────────────────────────────────────────────────────
//
// The files on disk, a page at a time. The server reads at most a bounded
// slice per request and says which byte range it covered; the pane keeps a
// window of at most MAX_FILE_RECORDS records and drops from the far end as it
// pages, remembering the offset it dropped from so paging back re-reads it.

const MAX_FILE_RECORDS = 3000;
const FILE_PAGE = 500;

const logFile = {
  files: [],
  name: null,
  current: false,
  // Byte range the pane covers, and the file's size when last read.
  start: 0,
  end: 0,
  size: 0,
  // Bumped per request, so a slow answer for a file no longer shown is dropped.
  req: 0,
};

export async function loadLogFiles() {
  const note = document.getElementById('logfile-note');
  let listing;
  try {
    const res = await api('api/log-files');
    if (!res) return;
    if (!res.ok) {
      note.textContent = `unavailable (${res.status})`;
      return;
    }
    listing = await res.json();
  } catch (_) {
    note.textContent = 'unavailable';
    return;
  }

  logFile.files = listing.files;
  document.getElementById('logfile-count').textContent = listing.files.length;

  if (!listing.files.length) {
    note.textContent = listing.writing
      ? `No log files yet in ${listing.dir}.`
      : 'This instance does not write log files — set file = true under [log] in the configuration.';
  } else {
    note.textContent = listing.writing
      ? `In ${listing.dir}. Pages are read from disk on demand; use Download for the whole file.`
      : `In ${listing.dir}. This instance no longer writes log files; these are from earlier runs.`;
  }

  const select = document.getElementById('logfile-select');
  clear(select);
  for (const f of listing.files) {
    const when = f.modified_unix_ms ? fmtDateTime(f.modified_unix_ms) : '';
    const label = `${f.name} · ${fmtBytes(f.size)}${f.current ? ' · current' : ` · ${when}`}`;
    const opt = el('option', null, label);
    opt.value = f.name;
    select.appendChild(opt);
  }

  const known = listing.files.some((f) => f.name === logFile.name);
  if (known) {
    select.value = logFile.name;
  } else if (listing.files.length) {
    openLogFile(listing.files[0].name);
  } else {
    showLogFile(false);
  }
}

function showLogFile(visible) {
  document.getElementById('logfile-nav').hidden = !visible;
  document.getElementById('logfile').hidden = !visible;
  document.getElementById('logfile-download').hidden = !visible;
}

async function fetchLogPage(params) {
  const query = new URLSearchParams(params);
  query.set('level', document.getElementById('logfile-level').value);
  query.set('limit', String(FILE_PAGE));
  const q = document.getElementById('logfile-q').value.trim();
  if (q) query.set('q', q);

  const req = ++logFile.req;
  const status = document.getElementById('logfile-status');
  status.textContent = 'loading…';
  try {
    const res = await api(`api/log-files/${encodeURIComponent(logFile.name)}?${query}`);
    if (!res || req !== logFile.req) return null;
    if (!res.ok) {
      const body = await res.json().catch(() => ({}));
      status.textContent = body.error || `unavailable (${res.status})`;
      return null;
    }
    const page = await res.json();
    return req === logFile.req ? page : null;
  } catch (_) {
    if (req === logFile.req) status.textContent = 'unavailable';
    return null;
  }
}

function fileRecord(record) {
  const node = el('div', `log-line ${record.level || ''}`);
  node.dataset.offset = record.offset;
  // `2026-09-30T10:00:00.123456+02:00  INFO ThreadId(03) target: message`:
  // split so the level is coloured like the live log's, with the date kept —
  // an old file spans days.
  const m = record.level && /^(\S+)\s+(\S+)\s+([\s\S]*)$/.exec(record.text);
  if (m) {
    node.appendChild(el('span', 'ts', `${m[1].slice(0, 10)} ${m[1].slice(11, 23)}`));
    node.appendChild(el('span', 'lvl', m[2]));
    node.appendChild(el('span', 'msg', m[3]));
  } else {
    node.appendChild(el('span', 'msg', record.text));
  }
  return node;
}

function recordsFragment(records) {
  const frag = document.createDocumentFragment();
  for (const r of records) frag.appendChild(fileRecord(r));
  return frag;
}

/** Open `name` (or re-open the current file) at its end, or at its start. */
export async function openLogFile(name, fromStart = false) {
  if (name) logFile.name = name;
  if (!logFile.name) return;
  const info = logFile.files.find((f) => f.name === logFile.name);
  logFile.current = Boolean(info && info.current);

  showLogFile(true);
  const download = document.getElementById('logfile-download');
  download.href = `api/log-files/${encodeURIComponent(logFile.name)}/download`;

  const page = await fetchLogPage(fromStart ? { after: 0 } : {});
  if (!page) return;

  const pane = document.getElementById('logfile');
  clear(pane);
  pane.appendChild(recordsFragment(page.records));
  Object.assign(logFile, { start: page.start, end: page.end, size: page.size });
  pane.scrollTop = fromStart ? 0 : pane.scrollHeight;
  renderLogFileStatus(page.records.length);
}

export async function loadOlderLogRecords() {
  if (logFile.start <= 0) return;
  const page = await fetchLogPage({ before: logFile.start });
  if (!page) return;

  const pane = document.getElementById('logfile');
  const height = pane.scrollHeight;
  pane.insertBefore(recordsFragment(page.records), pane.firstChild);
  // Keep what the reader was looking at in place.
  pane.scrollTop += pane.scrollHeight - height;
  logFile.start = page.start;
  logFile.size = page.size;

  let dropped = null;
  while (pane.childElementCount > MAX_FILE_RECORDS) {
    dropped = pane.lastChild;
    pane.removeChild(dropped);
  }
  if (dropped) logFile.end = Number(dropped.dataset.offset);
  renderLogFileStatus(page.records.length);
}

export async function loadNewerLogRecords() {
  const page = await fetchLogPage({ after: logFile.end });
  if (!page) return;

  const pane = document.getElementById('logfile');
  pane.appendChild(recordsFragment(page.records));
  logFile.end = page.end;
  logFile.size = page.size;

  let trimmed = false;
  while (pane.childElementCount > MAX_FILE_RECORDS) {
    const height = pane.scrollHeight;
    pane.removeChild(pane.firstChild);
    pane.scrollTop -= height - pane.scrollHeight;
    trimmed = true;
  }
  if (trimmed) logFile.start = Number(pane.firstChild.dataset.offset);
  renderLogFileStatus(page.records.length);
}

function renderLogFileStatus(lastPage) {
  const pane = document.getElementById('logfile');
  const shown = pane.childElementCount;
  const bytes = (n) => (n ? fmtBytes(n) : '0 B');
  let text = `${shown} records · ${bytes(logFile.start)}–${bytes(logFile.end)} of ${bytes(logFile.size)}`;
  // A filter that matched nothing in the slice read: the page still moved.
  if (!lastPage) text += ' · no matches in the last slice read, page on to keep searching';
  document.getElementById('logfile-status').textContent = text;

  const atStart = logFile.start <= 0;
  // The current file keeps growing, so there may be something newer to read.
  const atEnd = logFile.end >= logFile.size && !logFile.current;
  document.getElementById('logfile-first').disabled = atStart;
  document.getElementById('logfile-older').disabled = atStart;
  document.getElementById('logfile-newer').disabled = atEnd;
}
