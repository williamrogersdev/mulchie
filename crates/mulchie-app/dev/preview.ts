// A browser preview of the dashboard and the tray panel, read-only, against
// the running engine. It serves `ui/` and stands in for the Tauri bridge:
// each `invoke` the UI makes is answered from the engine's HTTP API with the
// read-only token, so nothing the preview does can change the machine.
// Commands that would act (plans, execute, settings, signals) are refused.
//
//   bun crates/mulchie-app/dev/preview.ts            # http://127.0.0.1:5274
//   open http://127.0.0.1:5274/#panel                # the tray panel
//
// MULCHIE_PORT, MULCHIE_TOKEN_FILE and PREVIEW_PORT override the defaults.
import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join, normalize } from 'node:path';

const UI = join(import.meta.dir, '..', 'ui');
const ENGINE = `http://127.0.0.1:${process.env.MULCHIE_PORT || 47474}`;
const TOKEN_FILE = process.env.MULCHIE_TOKEN_FILE || join(process.env.XDG_CONFIG_HOME || join(homedir(), '.config'), 'mulchie', 'token.read');
const PORT = Number(process.env.PREVIEW_PORT || 5274);

const token = () => readFileSync(TOKEN_FILE, 'utf8').trim();

async function engine(path: string) {
  const r = await fetch(ENGINE + path, { headers: { authorization: `Bearer ${token()}` } });
  const text = await r.text();
  if (!r.ok) throw new Error(`${path}: ${r.status} ${text.slice(0, 200)}`);
  return text ? JSON.parse(text) : null;
}

// The same revision idea as the app's view.rs: enough to tell a change.
const rev = (v: unknown) => String(Bun.hash(JSON.stringify(v ?? null)));

const conn = { mode: 'client', port: Number(process.env.MULCHIE_PORT || 47474), engine_pid: null, detail: 'Read-only browser preview', since_unix: null };

const q = (o: Record<string, unknown>) => {
  const p = Object.entries(o).filter(([, v]) => v != null).map(([k, v]) => `${k}=${encodeURIComponent(String(v))}`);
  return p.length ? '?' + p.join('&') : '';
};

const commands: Record<string, (a: any) => Promise<unknown>> = {
  async get_state() {
    try {
      const s = await engine('/v1/state');
      const { actions, config, ...rest } = s;
      return { conn, state: { ...rest, actions_rev: rev(actions?.[0]) + ':' + (actions?.length || 0), actions_count: actions?.length || 0, config_rev: rev(config) }, error: null };
    } catch (e) {
      return { conn: { ...conn, mode: 'disconnected', detail: String(e) }, state: null, error: String(e) };
    }
  },
  get_history: a => engine('/v1/history' + q({ since: a?.since || 0 })),
  async get_config() {
    const s = await engine('/v1/state');
    return { config: s.config, config_error: s.config_error, rev: rev(s.config), editable: false, path: '(preview)', revision: null };
  },
  async get_actions() {
    const s = await engine('/v1/state');
    return { actions: s.actions || [], rev: rev(s.actions?.[0]) + ':' + (s.actions?.length || 0) };
  },
  sessions: () => engine('/v1/sessions'),
  session_detail: a => engine(`/v1/sessions/${encodeURIComponent(a.id)}`),
  session_events: a => engine(`/v1/sessions/${encodeURIComponent(a.id)}/events` + q({ since: a.since, limit: a.limit, tail: a.tail, before: a.before })),
  limits_status: () => engine('/v1/limits/status'),
  updates_status: () => engine('/v1/updates'),
  issues: a => engine('/v1/issues' + q({ status: a?.status, kind: a?.kind })),
  timings: a => engine('/v1/timings' + q({ limit: a?.limit ?? 50 })),
  commits: a => engine('/v1/commits' + q({ limit: a?.limit ?? 100 })),
  devservers: a => engine('/v1/devservers' + q({ limit: a?.limit ?? 50 })),
  otel_report: a => engine('/v1/otel' + q({ minutes: a?.minutes ?? 15 })),
  deploys: () => engine('/v1/deploys'),
  integrations_status: () => engine('/v1/integrations'),
  process_detail: a => engine(`/v1/process/${a.pid}`),
  async integration() {
    return { port: conn.port, mode: 'client', token_path: '(hidden in preview)', token: null, token_error: null, cli_path: '/opt/homebrew/bin/mulchie', cli_linked: null, cli_other: null, home: homedir(), backups_dir: join(homedir(), '.config/mulchie/backups'), version: 'preview', updates_configured: true };
  },
  window_visible: async () => true,
  app_update: async () => ({ available: null }),
  fit_panel: async () => null,
  hide_panel: async () => null,
};

const SHIM = `<script>
window.__TAURI__ = { core: { invoke: async (cmd, args) => {
  const r = await fetch('/__invoke', { method: 'POST', body: JSON.stringify({ cmd, args: args || {} }) });
  const j = await r.json();
  if (!r.ok) throw j.error;
  return j.result;
} }, event: { listen: async () => () => {} } };
</script>`;

Bun.serve({
  port: PORT,
  hostname: '127.0.0.1',
  async fetch(req) {
    const url = new URL(req.url);
    if (url.pathname === '/__invoke' && req.method === 'POST') {
      const { cmd, args } = await req.json();
      const fn = commands[cmd];
      if (!fn) return Response.json({ error: `The preview is read-only: "${cmd}" is not available here.` }, { status: 400 });
      try { return Response.json({ result: await fn(args) }); } catch (e) { return Response.json({ error: String(e) }, { status: 500 }); }
    }
    const rel = normalize(url.pathname === '/' ? '/index.html' : url.pathname);
    if (rel.includes('..')) return new Response('no', { status: 400 });
    const file = Bun.file(join(UI, rel));
    if (!(await file.exists())) return new Response('not found', { status: 404 });
    if (rel === '/index.html') return new Response((await file.text()).replace('<head>', '<head>' + SHIM), { headers: { 'content-type': 'text/html' } });
    return new Response(file);
  },
});
console.log(`Mulchie dashboard preview (read-only): http://127.0.0.1:${PORT}  ·  tray panel: http://127.0.0.1:${PORT}/#panel`);
