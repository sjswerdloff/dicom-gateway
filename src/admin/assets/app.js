/*
 * DICOM Gateway admin UI.
 *
 * Consumes the same Snapshot the observe endpoint sends the TUI: one `hello`
 * with the static configuration, then an incremental snapshot per second.
 *
 * Everything rendered here — peer AE titles, log messages, subscription
 * endpoints — originates outside the gateway, so every value reaches the DOM
 * through textContent and never through innerHTML.
 */

// The page is split into ES modules: a second declaration of one name is an error at
// load time instead of silently replacing the first.

import { api, makeResizable, session, toLogin } from './common.js';
import { connect, drawTopology, renderTransfers, showDetail, updateUptime } from './live.js';
import {
  httpRequests, loadHttpRequests, panelShown, renderAssocs, showAssocDetail,
  showHttpRequestDetail
} from './assocs.js';
import { loadNewerLogRecords, loadOlderLogRecords, openLogFile, rerenderLog } from './logs.js';
import { loadSubscriptions } from './subscriptions.js';
import {
  PERF_PHASES_KEY, initPerfSections, loadPerf, loadStoredJson, perf, renderPerf,
  setSummaryPhases, storeJson
} from './perf.js';
import {
  clearClientSelection, selectOnlyClient, setChartMode, setClientSelected, setKindRecorded,
  setKindsHidden
} from './perf_clients.js';
import {
  hidePerfTooltip, nearestPoint, perfHover, resetPerf, showPerfDetail
} from './perf_chart.js';
import { forgetSopClass, loadSopClasses, sopClasses } from './sop_classes.js';
import { selectTab, tabs } from './tabs.js';

// ── Wiring ──────────────────────────────────────────────────────────────────

function init() {
  const logout = document.getElementById('logout');
  if (session.user) {
    logout.hidden = false;
    logout.textContent = `Sign out ${session.user}`;
    logout.addEventListener('click', async () => {
      await api('logout', { method: 'POST' });
      toLogin();
    });
  }

  document.getElementById('log-level').addEventListener('change', rerenderLog);
  document.getElementById('logfile-select').addEventListener('change', (ev) => openLogFile(ev.target.value));
  document.getElementById('logfile-level').addEventListener('change', () => openLogFile());
  // `change` fires on Enter and on leaving the field — not per keystroke,
  // which would scan the file once per letter typed.
  document.getElementById('logfile-q').addEventListener('change', () => openLogFile());
  document.getElementById('logfile-first').addEventListener('click', () => openLogFile(null, true));
  document.getElementById('logfile-last').addEventListener('click', () => openLogFile());
  document.getElementById('logfile-older').addEventListener('click', loadOlderLogRecords);
  document.getElementById('logfile-newer').addEventListener('click', loadNewerLogRecords);
  document.getElementById('transfer-filter').addEventListener('change', renderTransfers);

  for (const tab of tabs) {
    tab.addEventListener('click', () => {
      if (!tab.disabled) selectTab(tab.dataset.tab);
    });
  }

  makeResizable(document.getElementById('transfer-table'), 'dicom-gateway.transfer-columns');

  document.getElementById('transfer-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-key]');
    if (row) showDetail(row.dataset.key);
  });

  // The lines are measured from the boxes, so anything that moves them —
  // a window resize, a wrapped line of text — has to redraw them.
  window.addEventListener('resize', drawTopology);
  if (window.ResizeObserver) {
    new ResizeObserver(drawTopology).observe(document.getElementById('topology'));
  }

  const detail = document.getElementById('detail');
  document.getElementById('detail-close').addEventListener('click', () => {
    detail.hidden = true;
  });
  detail.addEventListener('click', (ev) => {
    if (ev.target === detail) detail.hidden = true;
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') detail.hidden = true;
  });

  document.getElementById('subs-reload').addEventListener('click', loadSubscriptions);

  document.getElementById('sop-reload').addEventListener('click', loadSopClasses);
  document.getElementById('sop-learned').addEventListener('click', (ev) => {
    const button = ev.target.closest('button[data-uid]');
    if (button) forgetSopClass(button.dataset.uid);
  });

  document.getElementById('perf-window').addEventListener('change', renderPerf);
  document.getElementById('perf-protocol').addEventListener('change', renderPerf);
  document.getElementById('perf-reset').addEventListener('click', resetPerf);

  const opFilter = document.getElementById('perf-op-filter');
  const opMenu = document.getElementById('perf-op-filter-menu');
  opMenu.addEventListener('change', (ev) => {
    const box = ev.target.closest('input[data-kind]');
    if (!box) return;
    if (box.dataset.role === 'record') setKindRecorded(box);
    else setKindsHidden([box.dataset.kind], !box.checked);
  });
  opMenu.addEventListener('click', (ev) => {
    const button = ev.target.closest('button[data-action]');
    if (!button || !perf.report) return;
    setKindsHidden(perf.report.kinds.map((k) => k.kind), button.dataset.action === 'none');
  });
  // A menu, not a disclosure: it closes when the pointer goes elsewhere.
  document.addEventListener('click', (ev) => {
    if (opFilter.open && !opFilter.contains(ev.target)) opFilter.open = false;
  });

  for (const id of ['perf-chart', 'perf-multiples']) {
    const chart = document.getElementById(id);
    chart.addEventListener('pointermove', perfHover);
    chart.addEventListener('pointerleave', hidePerfTooltip);
    chart.addEventListener('click', (ev) => {
      const title = ev.target.closest('button[data-client]');
      if (title) {
        selectOnlyClient(title.dataset.client);
        return;
      }
      const point = nearestPoint(ev);
      if (point) showPerfDetail(point.op.seq);
    });
  }
  const chartMode = document.getElementById('perf-chart-mode');
  chartMode.value = perf.chartMode;
  chartMode.addEventListener('change', () => {
    setChartMode(chartMode.value);
    renderPerf();
  });

  const phases = document.getElementById('perf-summary-phases');
  setSummaryPhases(loadStoredJson(PERF_PHASES_KEY, false) === true);
  phases.addEventListener('change', () => {
    setSummaryPhases(phases.checked);
    storeJson(PERF_PHASES_KEY, phases.checked);
  });
  document.getElementById('perf-ops-all').addEventListener('click', () => {
    perf.showAllOps = !perf.showAllOps;
    renderPerf();
  });
  initPerfSections();

  const clientTable = document.getElementById('perf-clients');
  clientTable.addEventListener('change', (ev) => {
    const box = ev.target.closest('input[data-client]');
    if (box) setClientSelected(box.dataset.client, box.checked);
  });
  // The whole row toggles, not only its box.
  clientTable.addEventListener('click', (ev) => {
    if (ev.target.closest('input')) return;
    const row = ev.target.closest('tr[data-client]');
    if (row) setClientSelected(row.dataset.client, !perf.selected.includes(row.dataset.client));
  });
  document.getElementById('perf-clients-clear').addEventListener('click', clearClientSelection);
  document.getElementById('assoc-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-id]');
    if (row) showAssocDetail(Number(row.dataset.id));
  });
  document.getElementById('assoc-direction').addEventListener('change', renderAssocs);
  document.getElementById('assoc-window').addEventListener('change', renderAssocs);
  document.getElementById('perf-assoc-link').addEventListener('click', () => selectTab('Associations'));
  document.getElementById('http-table').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-id]');
    if (row) showHttpRequestDetail(row.dataset.id);
  });
  document.getElementById('perf-ops').addEventListener('click', (ev) => {
    const row = ev.target.closest('tr[data-seq]');
    if (row) showPerfDetail(Number(row.dataset.seq));
  });
  // The chart is laid out to its container's width.
  window.addEventListener('resize', () => {
    if (perf.timer && panelShown('Performance')) renderPerf();
  });
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && perf.timer) loadPerf();
    if (!document.hidden && sopClasses.timer) loadSopClasses();
    if (!document.hidden && httpRequests.timer) loadHttpRequests();
  });

  setInterval(updateUptime, 1000);
  connect();
}

init();
