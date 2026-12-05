// The Agents view, the dashboard's home. It answers the three questions a
// person brings to Mulchie: are my agents all right, does anything need me,
// and what did Mulchie handle on its own. Everything else (processes, apps,
// workspaces, charts) sits behind a row or the machine figures in the header,
// and agents reach all of it through the MCP server.
import { st } from '../store.js';
import { $, $$, into, esc, B, ago, tilde } from '../util.js';
import { findings, idleSecs, watchFindings } from '../findings.js';
import { cpuSummary, memSummary, shortLabel } from '../consumers.js';

const IDLE_LONG = 3600;

// What a running session is doing now, most urgent first: over a limit,
// waiting for a build slot, building, working, or idle (and for how long).
const STATES = {
  over: { word: 'Over a limit', lvl: 'warn', rank: 0 },
  waiting: { word: 'Waiting for a build slot', lvl: 'info', rank: 1 },
  building: { word: 'Building', lvl: 'ok', rank: 2 },
  working: { word: 'Working', lvl: 'ok', rank: 3 },
  idle: { word: 'Idle', lvl: 'idle', rank: 4 },
};

function agentRows(S) {
  const s = S.snapshot;
  const ws = new Map(s.workspaces.map(w => [w.path, w]));
  const wts = new Map((S.diskmap?.worktrees || []).map(w => [w.path, w]));
  const over = new Set((S.sessions?.breaches || []).filter(b => b.cleared_unix == null).map(b => b.session_id));
  const waitingPids = new Set((S.slots?.waiting || []).map(w => w.pid));
  return (S.sessions?.list || []).filter(r => r.status === 'running').map(r => {
    const w = ws.get(r.workspace), wt = wts.get(r.workspace);
    const idle = idleSecs(r) ?? 0;
    const waiting = !!w?.procs?.some(p => waitingPids.has(p.pid));
    const state = over.has(r.id) ? 'over' : waiting ? 'waiting' : (r.build_slots > 0 || w?.builds > 0) ? 'building' : idle < 120 ? 'working' : 'idle';
    // A session counts what it started; its folder also counts builds run
    // through `mulchie run` or another terminal. Show the larger.
    const cores = Math.max(r.cpu_cores || 0, (w?.cpu_pct || 0) / 100);
    const mem = Math.max((r.memory_mb || 0) * 1048576, w?.mem_bytes || 0);
    const repo = w?.repo || wt?.repo_name || (r.workspace ? r.workspace.split('/').filter(Boolean).slice(-1)[0] : 'no folder');
    const name = w?.name || wt?.name || '';
    const branch = w?.branch || wt?.branch || (wt?.detached ? 'detached' : '');
    return { r, state, idle, cores, mem, repo, name, branch, disk: wt?.bytes ?? null, dirty: wt?.dirty_files || 0 };
  });
}

const FILTERS = {
  all: () => true,
  active: a => a.state !== 'idle',
  waiting: a => a.state === 'waiting' || a.state === 'over',
  idle: a => a.state === 'idle',
};
const FILTER_WORD = { all: 'All', active: 'Working', waiting: 'Waiting or over a limit', idle: 'Idle' };

const coresText = c => c >= 10 ? c.toFixed(0) : c >= 0.05 ? c.toFixed(1) : '0';

function stateHtml(a) {
  const d = STATES[a.state];
  const word = a.state === 'idle' ? `Idle ${ago(a.r.last_active_unix)}` : d.word;
  return `<span class="st ${d.lvl}"><i></i>${esc(word)}</span>`;
}

function rowHtml(a, sel) {
  const r = a.r, where = [a.name ? shortLabel(`${a.repo} › ${a.name}`, 60) : a.repo, a.branch].filter(Boolean).join(' · ');
  const action = a.state === 'idle' && a.idle >= IDLE_LONG
    ? `<button class="btn sm" data-da="s-end" data-arg="${esc(r.id)}" title="Review, then ask this agent and everything it started to quit">End…</button>`
    : `<button class="btn sm ghost" data-d="session" data-dk="${esc(r.id)}">Details</button>`;
  return `<div class="arow${sel === r.id ? ' sel' : ''}" role="button" tabindex="0" data-d="session" data-dk="${esc(r.id)}" aria-label="${esc(`${r.agent} in ${where}: ${STATES[a.state].word}`)}">
    <div class="who"><div class="nm">${esc(where || 'no folder')}</div><div class="sub" title="${esc(r.workspace || '')}">${esc(r.agent)} · ${esc(r.workspace ? tilde(r.workspace) : 'no workspace')}</div></div>
    <div>${stateHtml(a)}</div>
    <div class="n">${coresText(a.cores)}<span class="u"> cores</span></div>
    <div class="n">${B(a.mem)}</div>
    <div class="n c-md">${a.disk == null ? '<span class="dim">—</span>' : B(a.disk)}${a.dirty ? `<span class="dirty" title="${a.dirty} uncommitted file(s)"> · ${a.dirty} changed</span>` : ''}</div>
    <div class="act">${action}</div></div>`;
}

// One line about the machine and one about the agents.
function headline(S, rows) {
  const n = k => rows.filter(a => a.state === k).length;
  const idleLong = rows.filter(a => a.state === 'idle' && a.idle >= IDLE_LONG).length;
  const busy = rows.length - n('idle');
  const h = S.health;
  const machine = h === 'critical' ? 'The machine is overloaded.' : h === 'strained' ? 'The machine is strained.' : h === 'busy' ? 'The machine is busy but keeping up.' : 'The machine is keeping up.';
  const cs = cpuSummary(S), ms = memSummary(S);
  const why = h === 'critical' || h === 'strained' ? [cs.level !== 'ok' && cs.headline, ms.level !== 'ok' && ms.headline].filter(Boolean).map(t => /[.!?]$/.test(t) ? t : t + '.').join(' ') : '';
  const parts = [];
  if (!rows.length) parts.push('No agent is running now.');
  else {
    parts.push(`${rows.length} agent${rows.length === 1 ? ' is' : 's are'} open: ${busy} working`);
    if (n('waiting')) parts[0] += `, ${n('waiting')} waiting for a build slot`;
    if (n('over')) parts[0] += `, ${n('over')} over a limit`;
    parts[0] += idleLong ? `, and ${idleLong} idle for over an hour.` : '.';
  }
  return { machine, sub: [why, ...parts].filter(Boolean).join(' ') };
}

// What Mulchie did on its own (not the person, not the watch log) in the
// last day, grouped into a few plain lines.
const OWN = new Set(['optimizer', 'limits', 'memory_guard', 'runaway', 'sessions', 'auto', 'api', 'mcp']);
function handled(acts) {
  const since = Date.now() / 1000 - 86400;
  const recent = acts.filter(a => a.at_unix >= since && OWN.has(a.source) && a.kind !== 'finding' && a.kind !== 'feedback');
  const by = (pred) => recent.filter(pred);
  const out = [];
  const freed = by(a => a.bytes > 0);
  if (freed.length) out.push([`Freed ${B(freed.reduce((t, a) => t + a.bytes, 0))}`, `${freed.length} cleanup${freed.length === 1 ? '' : 's'} by agents and Mulchie, each backed up first`]);
  const throttle = by(a => a.kind === 'throttle');
  if (throttle.length) out.push(['Lowered build priority', `${throttle.length} time${throttle.length === 1 ? '' : 's'} while the CPU or memory was full`]);
  const guard = by(a => a.source === 'memory_guard' || a.source === 'runaway');
  if (guard.length) out.push(['Stopped runaway work', `${guard.length} time${guard.length === 1 ? '' : 's'}: a command that kept restarting itself, or low memory`]);
  const lim = by(a => a.source === 'limits' || a.source === 'sessions');
  if (lim.length) out.push(['Held agents to their limits', `${lim.length} action${lim.length === 1 ? '' : 's'}`]);
  return out;
}

// The link to every observation, the dismissed ones included, in the
// inspector: the one place a dismissed observation can be shown again.
function allObsLink(S) {
  const open = watchFindings(S).length, dis = watchFindings(S, true).length;
  if (!open && !dis) return '';
  return `<div class="more-note"><a class="lnk" role="button" tabindex="0" data-d="findings" data-dk="">All observations (${open}${dis ? ` · ${dis} dismissed` : ''})</a></div>`;
}

function needsHtml(list, S) {
  if (!list.length) return '<div class="empty-note">Nothing needs you. Mulchie and the agents are handling the rest.</div>' + allObsLink(S);
  return list.slice(0, 6).map(f => {
    const go = f.open ? `data-d="${esc(f.open[0])}" data-dk="${esc(f.open[1])}"` : `data-go="${esc(f.go || 'home')}"`;
    return `<div class="need ${esc(f.lvl)}"><div class="nt" role="button" tabindex="0" ${go}>${esc(f.t)}</div>
      ${f.d ? `<div class="nd">${esc(f.d)}</div>` : ''}
      ${f.act ? `<div class="na"><button class="btn ${f.lvl === 'bad' || f.lvl === 'warn' ? 'pri' : ''}" data-run="${esc(f.act.run)}">${esc(f.act.label)}</button></div>` : ''}</div>`;
  }).join('') + (list.length > 6 ? `<div class="more-note">and ${list.length - 6} more</div>` : '') + allObsLink(S);
}

export function renderHome() {
  const S = st.S, ui = st.ui;
  const rows = agentRows(S);
  const f = ui.hF || 'all';
  const h = headline(S, rows);
  into($('#hHead')).html = `<h1>${esc(h.machine)}</h1><p>${esc(h.sub)}</p>`;
  $$('#hSeg button').forEach(b => {
    const k = b.dataset.hf;
    b.classList.toggle('on', k === f);
    b.textContent = `${FILTER_WORD[k]} ${rows.filter(FILTERS[k]).length}`;
  });
  const shown = rows.filter(FILTERS[f]).sort((a, b) => STATES[a.state].rank - STATES[b.state].rank || b.cores - a.cores || a.idle - b.idle);
  const sel = st.ui.detail?.type === 'session' ? st.ui.detail.key : null;
  let body;
  if (!shown.length) body = `<div class="empty-note">${S.sessions?.enabled === false ? 'Session tracking is off (sessions.enabled in Settings).' : rows.length ? 'No agent matches this filter.' : 'No agent is running. Sessions appear here when Claude Code, Codex, Cursor or another agent starts.'}</div>`;
  else if (ui.hGroup !== false) {
    const groups = new Map();
    for (const a of shown) { if (!groups.has(a.repo)) groups.set(a.repo, []); groups.get(a.repo).push(a); }
    body = [...groups].map(([repo, list]) => `<div class="agroup"><span>${esc(repo)}</span><span class="dim">${list.length}</span></div>` + list.map(a => rowHtml(a, sel)).join('')).join('');
  } else body = shown.map(a => rowHtml(a, sel)).join('');
  into($('#hRows')).html = body;
  $('#hGroup').checked = ui.hGroup !== false;

  into($('#hNeeds')).html = needsHtml(findings(), S);
  const done = handled(st.actions || []);
  into($('#hDone')).html = done.length
    ? `<ul>${done.map(([t, d]) => `<li><b>${esc(t)}</b> <span>${esc(d)}</span></li>`).join('')}</ul>`
    : '<div class="empty-note">Nothing yet today.</div>';
}
