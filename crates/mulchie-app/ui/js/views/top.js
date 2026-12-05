// The header (health, the machine in four figures, the nav counters) and the
// row of sub-pages under it. The four destinations are Agents, Disk, History
// and Settings; the detail pages behind them (sessions, workspaces, apps,
// processes, issues, performance, connecting agents) are reached from the
// sub-page row, from a row's inspector or from a finding.
import { st } from '../store.js';
import { $, $$, into, esc, B, P } from '../util.js';
import { notices, noticesHtml, modeTitle } from '../findings.js';

// Each view's place: the nav item it belongs to, and the sub-pages shown
// while it is open (none for a group of one).
export const GROUPS = {
  home: [['home', 'Agents'], ['sessions', 'All sessions'], ['workspaces', 'Workspaces'], ['apps', 'Apps'], ['processes', 'Processes']],
  disk: [['disk', 'Disk']],
  activity: [['activity', 'What happened'], ['issues', 'Recurring problems'], ['performance', 'Performance']],
  settings: [['settings', 'Settings'], ['agents', 'Connect agents']],
};
export const groupOf = v => Object.keys(GROUPS).find(g => GROUPS[g].some(([x]) => x === v)) || 'home';

export function renderSubnav(v) {
  const g = GROUPS[groupOf(v)];
  $$('header.top nav a').forEach(a => { const on = a.dataset.v === groupOf(v); a.classList.toggle('on', on); a.setAttribute('aria-current', on ? 'page' : 'false'); });
  into($('#subnav')).html = g.length < 2 ? '' : `<div class="tabs" role="tablist">${g.map(([k, l]) =>
    `<a role="tab" tabindex="0" aria-selected="${k === v}" class="${k === v ? 'on' : ''}" data-go="${k}">${esc(l)}</a>`).join('')}</div>`;
  $('#subnav').classList.toggle('on', g.length > 1);
}

export function renderTop() {
  const S = st.S;
  into($('#dNotices')).html = noticesHtml(notices());
  if (!S) return;
  const s = S.snapshot, hc = st.conn?.mode === 'disconnected' || st.error ? 'stale' : S.health;
  const el = $('#tHealth');
  el.querySelector('.dot').className = 'dot ' + hc;
  el.querySelector('span:last-child').textContent = hc;
  el.title = `Health: ${hc}. ${modeTitle()}`;
  const set = (id, text, cls = '') => { const e = $(id); e.textContent = text; e.className = cls; };
  set('#tCpu', P(s.cpu_pct), s.cpu_pct > 90 ? 'warn' : '');
  set('#tMem', `${B(s.mem_total - s.mem_available, 0)} / ${B(s.mem_total, 0)}`, s.mem_total && s.mem_available / s.mem_total < 0.1 ? 'bad' : '');
  set('#tDisk', `${B(s.disk_free, 0)} free`, S.config && s.disk_free / 1e9 < S.config.low_disk_gb ? 'bad' : '');
  set('#tSlots', `${S.slots.active.length}/${S.slots.capacity}` + (S.slots.waiting.length ? ` · ${S.slots.waiting.length} waiting` : ''));
  $('#nSess').textContent = S.sessions?.running || '';
  $('#nDisk').textContent = S.diskmap?.sweepable_bytes > 1e9 ? B(S.diskmap.sweepable_bytes, 0) : '';
  $('#nIssues').textContent = S.issue_counts?.active || '';
}
