//! Aset Web UI + PWA bawaan yang tertanam langsung di dalam binary `selen` (`selen web`, Tahap W3-B).
//! Tanpa Node.js, tanpa build tool: satu binary `selen` langsung menyajikan UI Moonlit/Daylight,
//! responsif mobile, i18n ID/EN natural, pemilih model live, pemilih workspace allowlist,
//! dialog approval interaktif, tampilan `💾 Selena improvement:`, serta manifest + Service Worker PWA.

pub const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <rect width="64" height="64" rx="16" fill="#090814"/>
  <path d="M36 14a18 18 0 1 0 14 29 14 14 0 1 1-14-29z" fill="#a78bfa"/>
  <circle cx="44" cy="20" r="3" fill="#e9d5ff"/>
</svg>"##;

pub const MANIFEST_JSON: &str = r##"{
  "name": "Selen Agent",
  "short_name": "Selen",
  "description": "SelenCode native Web UI & PWA",
  "start_url": "/",
  "scope": "/",
  "display": "standalone",
  "background_color": "#090814",
  "theme_color": "#090814",
  "icons": [
    {
      "src": "/favicon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}"##;

pub const SERVICE_WORKER_JS: &str = r##"const CACHE = 'selen-native-pwa-v1';
self.addEventListener('install', (e) => {
  self.skipWaiting();
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(['/manifest.webmanifest', '/favicon.svg'])).catch(() => {}));
});
self.addEventListener('activate', (e) => {
  e.waitUntil(caches.keys().then((ks) => Promise.all(ks.filter((k) => k !== CACHE).map((k) => caches.delete(k)))).then(() => self.clients.claim()));
});
self.addEventListener('fetch', (e) => {
  const req = e.request;
  if (req.method !== 'GET') return;
  const u = new URL(req.url);
  if (u.origin !== self.location.origin) return;
  if (u.pathname.startsWith('/api/') || u.pathname === '/login') return;
  if (u.pathname === '/favicon.svg' || u.pathname === '/manifest.webmanifest' || u.pathname.startsWith('/icons/')) {
    e.respondWith(caches.match(req).then((r) => r || fetch(req).then((res) => {
      if (res.ok) { const cp = res.clone(); caches.open(CACHE).then((c) => c.put(req, cp)); }
      return res;
    })));
  }
});
"##;

pub const LOGIN_HTML: &str = r##"<!doctype html>
<html lang="id" data-theme="moonlit">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<meta name="theme-color" content="#090814"/>
<link rel="manifest" href="/manifest.webmanifest"/>
<link rel="icon" href="/favicon.svg" type="image/svg+xml"/>
<title>Login — Selen Agent</title>
<style>
*{box-sizing:border-box}
body{margin:0;min-height:100dvh;display:grid;place-items:center;background:#090814;color:#ebeaf6;font-family:system-ui,-apple-system,Segoe UI,Roboto,sans-serif;padding:16px}
.card{width:100%;max-width:380px;background:#121024;border:1px solid #262246;border-radius:16px;padding:24px;box-shadow:0 20px 60px rgba(0,0,0,.45)}
.brand{display:flex;align-items:center;gap:10px;font-weight:600;font-size:18px;margin-bottom:6px}
.sub{color:#9a96b8;font-size:13px;margin:0 0 18px;line-height:1.45}
input{width:100%;padding:11px 13px;border-radius:10px;border:1px solid #2d2854;background:#0b0a18;color:#fff;font-size:14px;outline:none}
input:focus{border-color:#8b5cf6}
button{margin-top:12px;width:100%;padding:11px;border-radius:10px;border:0;background:#7c3aed;color:#fff;font-weight:600;font-size:14px;cursor:pointer}
button:hover{background:#6d28d9}
.err{margin-top:10px;color:#fca5a5;font-size:12.5px;min-height:18px}
</style>
</head>
<body>
<form class="card" id="f">
  <div class="brand"><img src="/favicon.svg" width="26" height="26" alt=""/>Selen Agent</div>
  <p class="sub">Masukkan <code>SELEN_WEBUI_TOKEN</code> untuk membuka Web UI dari jaringan eksternal.</p>
  <input id="tok" type="password" placeholder="Access token…" autocomplete="current-password" required/>
  <button type="submit">Login</button>
  <div class="err" id="err"></div>
</form>
<script>
document.getElementById('f').addEventListener('submit', async (e) => {
  e.preventDefault();
  const err = document.getElementById('err');
  err.textContent = '';
  const token = document.getElementById('tok').value.trim();
  const res = await fetch('/api/auth/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token })
  });
  if (res.ok) {
    const next = new URLSearchParams(location.search).get('next') || '/';
    location.href = next.startsWith('/') ? next : '/';
  } else {
    const j = await res.json().catch(() => ({}));
    err.textContent = j.error || 'Token tidak valid.';
  }
});
</script>
</body>
</html>
"##;

pub const INDEX_HTML: &str = r##"<!doctype html>
<html lang="id" data-theme="moonlit">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover"/>
<meta name="theme-color" content="#090814"/>
<meta name="apple-mobile-web-app-capable" content="yes"/>
<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent"/>
<link rel="manifest" href="/manifest.webmanifest"/>
<link rel="icon" href="/favicon.svg" type="image/svg+xml"/>
<title>Selen Agent — Web UI</title>
<style>
:root,[data-theme="moonlit"]{--bg:#090814;--bg2:#100e20;--surface:#16132b;--border:#262246;--text:#ebeaf6;--muted:#9a96b8;--accent:#8b5cf6;--accent-soft:rgba(139,92,246,.16);--ok:#34d399;--err:#f87171}
[data-theme="daylight"]{--bg:#f7f7fb;--bg2:#ffffff;--surface:#ffffff;--border:#e4e4ef;--text:#17152a;--muted:#656182;--accent:#6d28d9;--accent-soft:rgba(109,40,217,.10);--ok:#059669;--err:#dc2626}
*{box-sizing:border-box}
html,body{margin:0;height:100%;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,Segoe UI,Roboto,sans-serif}
.app{display:grid;grid-template-rows:52px 1fr;height:100dvh;overflow:hidden}
header{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:0 12px;border-bottom:1px solid var(--border);background:var(--bg2)}
.h-left,.h-right{display:flex;align-items:center;gap:6px;min-width:0}
.brand{display:flex;align-items:center;gap:7px;font-weight:600;font-size:15px}
.dot{width:8px;height:8px;border-radius:50%;background:var(--ok);flex-shrink:0}
.pill,select,button.icon{background:var(--surface);color:var(--text);border:1px solid var(--border);border-radius:9px;padding:6px 10px;font-size:12.5px;cursor:pointer;max-width:190px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.pill.active{border-color:var(--accent);background:var(--accent-soft)}
.body{display:grid;grid-template-columns:260px 1fr;min-height:0;overflow:hidden}
aside{border-right:1px solid var(--border);background:var(--bg2);display:flex;flex-direction:column;min-height:0;padding:10px;gap:8px}
.tabs{display:grid;grid-template-columns:1fr 1fr;gap:6px}
.sessions{flex:1;overflow-y:auto;display:flex;flex-direction:column;gap:4px}
.s-item{text-align:left;width:100%;padding:9px 10px;border-radius:10px;border:1px solid transparent;background:transparent;color:var(--text);cursor:pointer}
.s-item:hover,.s-item.active{background:var(--surface);border-color:var(--border)}
.s-title{font-size:13px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.s-meta{font-size:11px;color:var(--muted);margin-top:2px}
main{display:flex;flex-direction:column;min-height:0;overflow:hidden}
.chat{flex:1;overflow-y:auto;padding:18px 16px;display:flex;flex-direction:column;gap:14px;max-width:820px;width:100%;margin:0 auto}
.msg{padding:12px 14px;border-radius:12px;border:1px solid var(--border);background:var(--surface);line-height:1.55;font-size:14px;white-space:pre-wrap;word-break:break-word}
.msg.user{align-self:flex-end;background:var(--accent-soft);border-color:var(--accent);max-width:85%}
.msg.assistant{align-self:stretch}
.tools,.imps{display:flex;flex-direction:column;gap:6px;margin-top:8px}
.tool-pill{font-family:ui-monospace,SFMono-Regular,Consolas,monospace;font-size:12px;padding:6px 9px;border-radius:8px;border:1px solid var(--border);background:var(--bg2);color:var(--muted)}
.imp-card{font-size:12.5px;padding:7px 10px;border-radius:9px;border:1px solid var(--accent);background:var(--accent-soft);color:var(--text)}
.composer{border-top:1px solid var(--border);padding:10px 14px;background:var(--bg2)}
.c-inner{max-width:820px;margin:0 auto;display:flex;flex-direction:column;gap:8px}
textarea{width:100%;resize:none;min-height:46px;max-height:160px;padding:10px 12px;border-radius:11px;border:1px solid var(--border);background:var(--surface);color:var(--text);font:inherit;font-size:14px;outline:none}
.c-bar{display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap}
.c-left{display:flex;align-items:center;gap:6px;flex-wrap:wrap}
.send{background:var(--accent);color:#fff;border:0;border-radius:9px;padding:7px 16px;font-weight:600;cursor:pointer}
.send:disabled{opacity:.5;cursor:not-allowed}
.modal-bg{position:fixed;inset:0;background:rgba(0,0,0,.6);display:none;place-items:center;padding:16px;z-index:50}
.modal-bg.open{display:grid}
.modal{width:100%;max-width:460px;background:var(--bg2);border:1px solid var(--border);border-radius:14px;padding:16px;display:flex;flex-direction:column;gap:10px;max-height:80dvh;overflow:auto}
.ws-btn{text-align:left;padding:9px 11px;border-radius:9px;border:1px solid var(--border);background:var(--surface);color:var(--text);cursor:pointer}
.ws-btn.active{border-color:var(--accent);background:var(--accent-soft)}
.mob-only{display:none}
@media(max-width:768px){
  .body{grid-template-columns:1fr}
  aside{position:fixed;inset:52px auto 0 0;width:min(82vw,300px);z-index:40;transform:translateX(-105%);transition:transform .2s}
  aside.open{transform:translateX(0)}
  .mob-only{display:inline-flex}
}
</style>
</head>
<body>
<div class="app">
  <header>
    <div class="h-left">
      <button class="icon mob-only" id="btnMenu" type="button">☰</button>
      <span class="brand"><span class="dot"></span>Selen</span>
      <button class="pill" id="btnWs" type="button">workspace</button>
    </div>
    <div class="h-right">
      <select id="selModel" title="Model"></select>
      <button class="icon" id="btnInstall" type="button" style="display:none">Install App</button>
      <button class="icon" id="btnTheme" type="button">◐</button>
      <button class="icon" id="btnLogout" type="button" style="display:none">Logout</button>
    </div>
  </header>
  <div class="body">
    <aside id="sidebar">
      <button class="pill" id="btnNew" type="button">+ Sesi Baru</button>
      <div class="tabs">
        <button class="pill active" id="tabWs" type="button">Workspace</button>
        <button class="pill" id="tabAll" type="button">All</button>
      </div>
      <div class="sessions" id="sessionList"></div>
    </aside>
    <main>
      <div class="chat" id="chat"></div>
      <div class="composer">
        <div class="c-inner">
          <textarea id="input" rows="2" placeholder="Kirim pesan ke Selen…"></textarea>
          <div class="c-bar">
            <div class="c-left">
              <button class="pill" id="btnPlan" type="button">Plan</button>
              <select id="selApproval">
                <option value="interactive">Approval: Ask</option>
                <option value="auto">Approval: Auto</option>
              </select>
            </div>
            <button class="send" id="btnSend" type="button">Kirim</button>
          </div>
        </div>
      </div>
    </main>
  </div>
</div>

<div class="modal-bg" id="wsModal">
  <div class="modal">
    <strong>Workspace</strong>
    <div id="wsList" style="display:flex;flex-direction:column;gap:6px"></div>
    <button class="pill" id="btnWsClose" type="button">Tutup</button>
  </div>
</div>

<div class="modal-bg" id="appModal">
  <div class="modal">
    <strong id="appTitle">Approval Required</strong>
    <pre id="appDetail" style="margin:0;white-space:pre-wrap;font-size:12px;color:var(--muted)"></pre>
    <div style="display:flex;gap:8px;justify-content:flex-end">
      <button class="pill" id="btnDeny" type="button">Tolak</button>
      <button class="send" id="btnApprove" type="button">Setujui</button>
    </div>
  </div>
</div>

<script>
const st = { status: null, scope: 'workspace', workspace: localStorage.getItem('selen_ws') || '', sessionId: null, planMode: false, streaming: false, runId: null, pendingApproval: null, installEv: null };
const $ = (id) => document.getElementById(id);

if ('serviceWorker' in navigator) navigator.serviceWorker.register('/sw.js').catch(() => {});
window.addEventListener('beforeinstallprompt', (e) => { e.preventDefault(); st.installEv = e; $('btnInstall').style.display = 'inline-flex'; });
$('btnInstall').onclick = async () => { if (!st.installEv) return; st.installEv.prompt(); await st.installEv.userChoice; st.installEv = null; $('btnInstall').style.display = 'none'; };

const savedTheme = localStorage.getItem('selen_theme') || 'moonlit';
document.documentElement.dataset.theme = savedTheme;
$('btnTheme').onclick = () => {
  const next = document.documentElement.dataset.theme === 'moonlit' ? 'daylight' : 'moonlit';
  document.documentElement.dataset.theme = next;
  localStorage.setItem('selen_theme', next);
};
$('btnMenu').onclick = () => $('sidebar').classList.toggle('open');
$('btnPlan').onclick = () => { st.planMode = !st.planMode; $('btnPlan').classList.toggle('active', st.planMode); };
$('btnNew').onclick = () => { st.sessionId = null; $('chat').innerHTML = ''; $('sidebar').classList.remove('open'); };
$('tabWs').onclick = () => { st.scope = 'workspace'; $('tabWs').classList.add('active'); $('tabAll').classList.remove('active'); loadSessions(); };
$('tabAll').onclick = () => { st.scope = 'all'; $('tabAll').classList.add('active'); $('tabWs').classList.remove('active'); loadSessions(); };
$('btnWs').onclick = () => { renderWsModal(); $('wsModal').classList.add('open'); };
$('btnWsClose').onclick = () => $('wsModal').classList.remove('open');
$('btnLogout').onclick = async () => { await fetch('/api/auth/logout', { method: 'POST' }); location.href = '/login'; };

async function sendApproval(decision) {
  if (!st.pendingApproval || !st.runId) return;
  const { id } = st.pendingApproval;
  st.pendingApproval = null;
  $('appModal').classList.remove('open');
  await fetch(`/api/runs/${encodeURIComponent(st.runId)}/approve`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ approvalId: id, decision })
  });
}
$('btnApprove').onclick = () => sendApproval('approve');
$('btnDeny').onclick = () => sendApproval('deny');

function renderWsModal() {
  const list = st.status?.allowedWorkspaces || [];
  $('wsList').innerHTML = '';
  for (const w of list) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'ws-btn' + (w.path === st.workspace ? ' active' : '');
    b.innerHTML = `<div><strong>${w.label}</strong></div><div style="font-size:11px;color:var(--muted)">${w.path}</div>`;
    b.onclick = () => { st.workspace = w.path; localStorage.setItem('selen_ws', w.path); $('btnWs').textContent = w.label; $('wsModal').classList.remove('open'); loadSessions(); };
    $('wsList').appendChild(b);
  }
}

async function init() {
  const r = await fetch('/api/status');
  if (r.status === 401) { location.href = '/login'; return; }
  st.status = await r.json();
  if (st.status.auth?.sessionActive) $('btnLogout').style.display = 'inline-flex';
  const wsList = st.status.allowedWorkspaces || [];
  if (!st.workspace || !wsList.some((w) => w.path === st.workspace)) {
    st.workspace = st.status.sandboxDir || wsList[0]?.path || '';
  }
  const activeWs = wsList.find((w) => w.path === st.workspace);
  $('btnWs').textContent = activeWs?.label || 'workspace';
  const sel = $('selModel');
  sel.innerHTML = '';
  for (const m of (st.status.models || [])) {
    const o = document.createElement('option');
    o.value = m.id; o.textContent = m.label || m.id;
    if (m.id === st.status.activeModel) o.selected = true;
    sel.appendChild(o);
  }
  await loadSessions();
}

async function loadSessions() {
  const q = st.scope === 'all' ? 'scope=all' : `scope=workspace&workspace=${encodeURIComponent(st.workspace)}`;
  const r = await fetch(`/api/sessions?${q}`);
  const d = await r.json();
  const box = $('sessionList');
  box.innerHTML = '';
  for (const s of (d.sessions || [])) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 's-item' + (s.id === st.sessionId ? ' active' : '');
    b.innerHTML = `<div class="s-title"></div><div class="s-meta"></div>`;
    b.querySelector('.s-title').textContent = s.title || s.id.slice(0, 8);
    b.querySelector('.s-meta').textContent = `${s.model || ''} · ${s.messageCount || 0} msg`;
    b.onclick = () => openSession(s.id);
    box.appendChild(b);
  }
}

async function openSession(id) {
  st.sessionId = id;
  $('sidebar').classList.remove('open');
  const r = await fetch(`/api/sessions/${encodeURIComponent(id)}`);
  const d = await r.json();
  const s = d.session || d;
  const chat = $('chat');
  chat.innerHTML = '';
  for (const m of (s.messages || [])) {
    const el = document.createElement('div');
    el.className = 'msg ' + (m.role === 'user' ? 'user' : 'assistant');
    el.textContent = m.content || '';
    chat.appendChild(el);
  }
  for (const imp of (s.improvements || [])) {
    const el = document.createElement('div');
    el.className = 'imp-card';
    el.textContent = imp.rawLine || `💾 Selena improvement: ${imp.text}`;
    chat.appendChild(el);
  }
  chat.scrollTop = chat.scrollHeight;
  loadSessions();
}

async function send() {
  const txt = $('input').value.trim();
  if (!txt || st.streaming) return;
  st.streaming = true;
  $('btnSend').disabled = true;
  $('input').value = '';
  const chat = $('chat');
  const uEl = document.createElement('div'); uEl.className = 'msg user'; uEl.textContent = txt; chat.appendChild(uEl);
  const aEl = document.createElement('div'); aEl.className = 'msg assistant'; aEl.textContent = '';
  const tBox = document.createElement('div'); tBox.className = 'tools';
  const iBox = document.createElement('div'); iBox.className = 'imps';
  chat.appendChild(aEl); chat.appendChild(tBox); chat.appendChild(iBox);
  chat.scrollTop = chat.scrollHeight;

  try {
    const res = await fetch('/api/chat/stream', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        message: txt,
        sessionId: st.sessionId,
        cwd: st.workspace,
        model: $('selModel').value || undefined,
        planMode: st.planMode,
        approvalMode: $('selApproval').value
      })
    });
    const reader = res.body.getReader();
    const dec = new TextDecoder();
    let buf = '';
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      const parts = buf.split('\n\n');
      buf = parts.pop() || '';
      for (const part of parts) {
        const line = part.split('\n').find((l) => l.startsWith('data: '));
        if (!line) continue;
        const ev = JSON.parse(line.slice(6));
        if (ev.runId) st.runId = ev.runId;
        if (ev.sessionId) st.sessionId = ev.sessionId;
        if (ev.type === 'delta') { aEl.textContent += ev.text || ''; chat.scrollTop = chat.scrollHeight; }
        else if (ev.type === 'tool_event') {
          const tp = document.createElement('div'); tp.className = 'tool-pill';
          tp.textContent = `[${ev.event?.status || 'tool'}] ${ev.event?.name || ''} ${ev.event?.summary || ''}`;
          tBox.appendChild(tp); chat.scrollTop = chat.scrollHeight;
        } else if (ev.type === 'improvement') {
          const ic = document.createElement('div'); ic.className = 'imp-card';
          ic.textContent = ev.item?.rawLine || `💾 Selena improvement: ${ev.item?.text || ''}`;
          iBox.appendChild(ic); chat.scrollTop = chat.scrollHeight;
        } else if (ev.type === 'approval_required') {
          st.pendingApproval = ev.approval;
          $('appTitle').textContent = ev.approval?.title || 'Approval Required';
          $('appDetail').textContent = ev.approval?.detail || '';
          $('appModal').classList.add('open');
        } else if (ev.type === 'error') {
          aEl.textContent += `\n[Error] ${ev.message || 'Gagal menjalankan giliran'}`;
        }
      }
    }
  } finally {
    st.streaming = false;
    $('btnSend').disabled = false;
    loadSessions();
  }
}

$('btnSend').onclick = send;
$('input').addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); send(); } });
init();
</script>
</body>
</html>
"##;
