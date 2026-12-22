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
 * The tabs, and which of them this instance has.
 */

import { drawTopology } from './live.js';
import { renderAssocs, setHttpRequestsPolling } from './assocs.js';
import { loadLogFiles } from './logs.js';
import { setPerfPolling } from './perf.js';
import { setSopClassesPolling } from './sop_classes.js';

// ── Tabs ────────────────────────────────────────────────────────────────────
//
// Simpler than the configuration page's: nothing here depends on a mode being
// edited, only on what this instance actually has. A tab for something the
// instance does not have is disabled with its reason, rather than removed, so
// the page has the same shape whatever the deployment.

export const tabs = Array.from(document.querySelectorAll('#tabs .tab'));
const panels = Array.from(document.querySelectorAll('[data-panel]'));

export function selectTab(name) {
  for (const tab of tabs) {
    const current = tab.dataset.tab === name;
    tab.classList.toggle('current', current);
    tab.setAttribute('aria-selected', String(current));
  }
  for (const panel of panels) {
    panel.hidden = panel.dataset.panel !== name;
  }
  // A diagram measured while its tab was hidden has no size to work from.
  if (name === 'Overview') drawTopology();
  // The Associations tab lists the recorder's closed associations too.
  setPerfPolling(name === 'Performance' || name === 'Associations');
  if (name === 'Associations') renderAssocs();
  setSopClassesPolling(name === 'SOP Classes');
  setHttpRequestsPolling(name === 'Associations');
  // Once per visit, not polled: sizes change, but paging reads live anyway.
  if (name === 'Log') loadLogFiles();
}

export function setTabAvailable(name, available) {
  const tab = tabs.find((t) => t.dataset.tab === name);
  if (!tab) return;
  tab.disabled = !available;
  if (!available && tab.dataset.reason) {
    tab.title = tab.dataset.reason;
  } else {
    tab.removeAttribute('title');
  }
  if (!available && tab.classList.contains('current')) selectTab('Overview');
}
