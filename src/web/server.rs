//! Server HTTP/1.1 + SSE native untuk `selen web` (Tahap W3-B + v0.5.42):
//! Menyajikan bundel SvelteKit SPA + PWA Lunar Slate tertanam (`assets/webui-spa.bin`),
//! autentikasi non-localhost (`SELEN_WEBUI_TOKEN`), allowlist workspace, `/api/models`,
//! `/api/providers` (sinkron 1-ke-1 ke `config.toml`), serta streaming chat SSE in-process.

use crate::config::{self, Config, ProviderCfg};
use crate::providers::openai::fetch_models_with_context;
use crate::providers::{Block, Message, Role};
use crate::security::{is_secret_file, normalize_sandbox_path, ApprovalRequest};
use crate::store::Store;
use crate::tools::send_file::{
    guess_download_mime, selen_data_root, validate_send_file_target_in_workspaces,
    WebDeliveredFile, TELEGRAM_MAX_FILE_BYTES,
};
use crate::web::auth::{
    build_auth_status_with_store, build_login_cookie, build_logout_cookie_for, check_csrf_origin,
    constant_time_eq, evaluate_auth_with_store, extract_cookie, generate_random_token_hex,
    has_presented_credentials, is_direct_localhost, is_https_or_remote, session_cookie_hash,
    token_generation_hash, AuthDecision, AUTH_COOKIE_NAME, AUTH_SESSION_TTL_SECS,
};
use crate::web::http::{
    read_http_request_checked, HttpReadError, HttpRequest, HttpResponse, SseWriter,
};
use crate::web::login_page::STANDALONE_LOGIN_HTML;
use crate::web::ui_assets;
use crate::web::uploads::{
    decode_base64_std, format_web_attachments_prompt, save_web_upload_bytes,
    validate_web_upload_rel_path, WebAttachmentRef, WEB_UPLOAD_MAX_BYTES,
};
use crate::web::workspace::{
    discover_allowed_workspaces, resolve_allowed_workspace, AllowedWorkspace,
};
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebModelOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct WebChatRequest {
    pub run_id: String,
    pub message: String,
    pub session_id: Option<String>,
    pub cwd: PathBuf,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub plan_mode: bool,
    pub auto_approve: bool,
    pub steer_rx: Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>>,
    pub ask_tx: Option<mpsc::Sender<crate::tools::ask::AskUserRequest>>,
}

/// Pemisah antar-langkah teks streaming di Web UI (v0.5.73): menjaga tiap kalimat progres
/// terpisah rapi baik saat live streaming maupun reload/reattach, tanpa membocorkan tag HTML
/// mentah bila dibatalkan atau disalin.
pub const WEB_STEP_BREAK_MARKER: &str = "\n\n\u{2063}\n\n";

/// Bersihkan penanda pemisah langkah streaming menjadi paragraf Markdown `\n\n` bersih
/// sebelum disimpan ke SQLite (mis. saat run dibatalkan di tengah proses).
pub fn strip_web_step_markers(raw: &str) -> String {
    raw.replace(WEB_STEP_BREAK_MARKER, "\n\n")
        .replace('\u{2063}', "")
}

#[derive(Debug, Clone)]
pub enum WebStreamEvent {
    Start {
        run_id: String,
        session_id: String,
    },
    Delta {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Plan {
        steps: Vec<crate::tools::plan::PlanStep>,
    },
    ToolEvent {
        name: String,
        status: String,
        summary: String,
    },
    Improvement {
        id: String,
        text: String,
        raw_line: String,
    },
    FileReady {
        file: WebDeliveredFile,
    },
    Done {
        session_id: String,
        final_text: String,
    },
    Error {
        message: String,
    },
    Info {
        message: String,
    },
    ModelUsed {
        model: String,
    },
}

#[async_trait]
pub trait WebChatExecutor: Send + Sync {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    );
}

#[derive(Debug, Clone)]
pub struct WebServerConfig {
    pub bind_addr: SocketAddr,
    pub default_workspace: PathBuf,
    pub extra_workspaces: Vec<String>,
    pub env_allowed_workspaces: Option<String>,
    pub auth_token: Option<String>,
    pub ui_dir: Option<PathBuf>,
    pub active_provider: String,
    pub active_model: String,
    pub key_configured: bool,
    pub models: Vec<WebModelOption>,
}

impl WebServerConfig {
    pub fn from_config(
        bind_addr: SocketAddr,
        default_workspace: PathBuf,
        cfg: &Config,
        auth_token: Option<String>,
        ui_dir: Option<PathBuf>,
    ) -> Self {
        let (active_provider, active_model, key_configured, mut models) =
            match cfg.resolve_provider(None) {
                Ok((pname, pcfg, key)) => {
                    let mut list: Vec<WebModelOption> = Vec::new();
                    if !pcfg.model.trim().is_empty() && pcfg.model != "(belum diatur)" {
                        list.push(WebModelOption {
                            id: pcfg.model.clone(),
                            label: pcfg.model.clone(),
                        });
                    }
                    for m in &pcfg.models {
                        if !list.iter().any(|x| x.id == *m) {
                            list.push(WebModelOption {
                                id: m.clone(),
                                label: m.clone(),
                            });
                        }
                    }
                    (pname, pcfg.model, !key.trim().is_empty(), list)
                }
                Err(_) => (
                    cfg.default_provider.clone(),
                    String::new(),
                    false,
                    Vec::new(),
                ),
            };
        if models.is_empty() && !active_model.is_empty() {
            models.push(WebModelOption {
                id: active_model.clone(),
                label: active_model.clone(),
            });
        }
        let env_allowed = std::env::var("SELEN_ALLOWED_WORKSPACES").ok();
        Self {
            bind_addr,
            default_workspace,
            extra_workspaces: cfg.sandbox.extra_workspaces.clone(),
            env_allowed_workspaces: env_allowed,
            auth_token,
            ui_dir,
            active_provider,
            active_model,
            key_configured,
            models,
        }
    }
}

#[derive(Clone)]
struct BroadcastFrame {
    seq: u64,
    event: String,
    payload: Value,
    terminal: bool,
}

struct PendingApprovalEntry {
    id: String,
    payload: Value,
    reply: oneshot::Sender<bool>,
}

struct PendingAskEntry {
    id: String,
    payload: Value,
    reply: oneshot::Sender<crate::tools::ask::AskUserAnswer>,
}

struct RunSnapshot {
    seq: u64,
    session_id: Option<String>,
    /// Jumlah pesan yang sudah ada di SQLite sebelum giliran run ini menulis balasan asisten baru
    /// (dipakai `handle_cancel` untuk mencegah duplikasi pesan selesai dengan penanda batal palsu — Z2).
    initial_db_msg_count: usize,
    text: String,
    reasoning: String,
    plan_steps: Vec<Value>,
    tool_events: Vec<Value>,
    improvements: Vec<Value>,
    files: Vec<Value>,
    /// Daftar path berkas unik yang benar-benar ditulis/diubah via `write_file`/`edit_file`/`lsp_rename`
    /// selama run ini berlangsung (v0.5.71 — agar `fileCount` di `/api/runs/active` akurat >= 1).
    written_files: Vec<String>,
    actual_model: Option<String>,
    approvals: Vec<PendingApprovalEntry>,
    asks: Vec<PendingAskEntry>,
    finished: bool,
    done_frame: Option<BroadcastFrame>,
}

struct ActiveRun {
    run_id: String,
    cwd: String,
    provider: String,
    model: String,
    plan_mode: bool,
    approval_mode: String,
    prompt_preview: String,
    started_at: String,
    started_instant: Instant,
    abort_exec: tokio::task::AbortHandle,
    abort_coord: Mutex<Option<tokio::task::AbortHandle>>,
    approve_all: Arc<AtomicBool>,
    approval_policy: Arc<Mutex<crate::security::ApprovalPolicy>>,
    resolved_tx: mpsc::UnboundedSender<(String, String)>,
    ask_resolved_tx: mpsc::UnboundedSender<(String, String)>,
    steer_tx: mpsc::UnboundedSender<String>,
    tx: broadcast::Sender<BroadcastFrame>,
    snap: Mutex<RunSnapshot>,
}

/// Cocokkan path `cwd` yang tersimpan di SQLite dengan path workspace kanonis
/// (tahan terhadap trailing slash maupun symlink Termux seperti `/sdcard` vs `/storage/emulated/0`).
fn paths_match_workspace(stored_cwd: &str, target_canon: &str) -> bool {
    let a = stored_cwd.trim().trim_end_matches(['/', '\\']);
    let b = target_canon.trim().trim_end_matches(['/', '\\']);
    if a == b {
        return true;
    }
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let norm_a = normalize_sandbox_path(Path::new(a));
    norm_a
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        == b
}

#[derive(Clone)]
struct RegisteredDownload {
    path: PathBuf,
    name: String,
    mime_type: String,
}

/// Registry file siap-unduh dengan eviksi FIFO deterministik (entri tertua keluar lebih dulu, v0.5.50).
#[derive(Default)]
struct DownloadRegistry {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashMap<String, RegisteredDownload>,
}

impl DownloadRegistry {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn insert(&mut self, id: String, item: RegisteredDownload) {
        if let Some(existing) = self.entries.get_mut(&id) {
            *existing = item;
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(id.clone());
        self.entries.insert(id, item);
    }

    fn get(&self, id: &str) -> Option<&RegisteredDownload> {
        self.entries.get(id)
    }
}

const LOGIN_MAX_FAILURES: usize = 8;
const LOGIN_WINDOW_SECS: u64 = 60;
const LOGIN_TRACKER_MAX_IPS: usize = 1_000;

/// Pembatas laju percobaan login gagal per IP untuk mencegah brute-force token (v0.5.50).
#[derive(Default)]
struct LoginRateLimiter {
    entries: HashMap<String, VecDeque<Instant>>,
    order: VecDeque<String>,
}

impl LoginRateLimiter {
    fn prune_key(&mut self, key: &str, now: Instant) {
        let window = Duration::from_secs(LOGIN_WINDOW_SECS);
        if let Some(q) = self.entries.get_mut(key) {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) >= window {
                    q.pop_front();
                } else {
                    break;
                }
            }
            if q.is_empty() {
                self.entries.remove(key);
            }
        }
    }

    fn check_locked(&mut self, key: &str, now: Instant) -> Option<u64> {
        self.prune_key(key, now);
        let q = self.entries.get(key)?;
        if q.len() >= LOGIN_MAX_FAILURES {
            let oldest = *q.front()?;
            let elapsed = now.saturating_duration_since(oldest).as_secs();
            let retry = LOGIN_WINDOW_SECS.saturating_sub(elapsed).max(1);
            Some(retry)
        } else {
            None
        }
    }

    fn record_failure(&mut self, key: &str, now: Instant) {
        self.prune_key(key, now);
        if !self.entries.contains_key(key) {
            while self.entries.len() >= LOGIN_TRACKER_MAX_IPS {
                if let Some(old_key) = self.order.pop_front() {
                    self.entries.remove(&old_key);
                } else {
                    break;
                }
            }
            self.order.push_back(key.to_string());
        }
        self.entries
            .entry(key.to_string())
            .or_default()
            .push_back(now);
    }

    fn clear(&mut self, key: &str) {
        self.entries.remove(key);
    }
}

fn client_rate_limit_key(req: &HttpRequest) -> String {
    let peer = req.peer_addr.ip();
    // Audit S2: hanya percaya header IP tepercaya dari tunnel Cloudflare (`CF-Connecting-IP` /
    // `True-Client-IP`) ketika koneksi tiba lewat loopback; JANGAN pernah memakai entri pertama
    // `X-Forwarded-For` karena dapat dipalsukan penyerang untuk memutar bucket rate limit.
    if peer.is_loopback() {
        for hdr in ["cf-connecting-ip", "true-client-ip"] {
            if let Some(ip) = req
                .headers
                .get(hdr)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && s.len() <= 64)
            {
                return ip.to_string();
            }
        }
    }
    peer.to_string()
}

struct SharedState {
    cfg: WebServerConfig,
    app_config: Arc<Mutex<Config>>,
    config_path: Option<PathBuf>,
    allowed_workspaces: Vec<AllowedWorkspace>,
    store: Arc<Store>,
    executor: Arc<dyn WebChatExecutor>,
    runs: Mutex<HashMap<String, Arc<ActiveRun>>>,
    downloads: Mutex<DownloadRegistry>,
    login_limiter: Mutex<LoginRateLimiter>,
}

pub struct WebServerHandle {
    pub addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl WebServerHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }

    pub async fn wait(self) {
        let _ = self.join.await;
    }
}

pub async fn start_web_server(
    cfg: WebServerConfig,
    store: Arc<Store>,
    executor: Arc<dyn WebChatExecutor>,
) -> Result<WebServerHandle> {
    let mut app_cfg = Config::empty();
    if !cfg.active_provider.is_empty() {
        app_cfg.default_provider = cfg.active_provider.clone();
        let saved: Vec<String> = cfg.models.iter().map(|m| m.id.clone()).collect();
        app_cfg.providers.insert(
            cfg.active_provider.clone(),
            ProviderCfg {
                kind: "openai".into(),
                base_url: None,
                model: cfg.active_model.clone(),
                models: saved,
                api_key_env: String::new(),
                api_key: None,
                price_in: None,
                price_out: None,
                context_limit: None,
                fallback: Vec::new(),
            },
        );
    }
    start_web_server_with_config(cfg, store, executor, Arc::new(Mutex::new(app_cfg)), None).await
}

pub async fn start_web_server_with_config(
    cfg: WebServerConfig,
    store: Arc<Store>,
    executor: Arc<dyn WebChatExecutor>,
    app_config: Arc<Mutex<Config>>,
    config_path: Option<PathBuf>,
) -> Result<WebServerHandle> {
    let listener = TcpListener::bind(cfg.bind_addr).await?;
    let addr = listener.local_addr()?;
    let allowed_workspaces = discover_allowed_workspaces(
        &cfg.default_workspace,
        &cfg.extra_workspaces,
        cfg.env_allowed_workspaces.as_deref(),
    );
    let state = Arc::new(SharedState {
        cfg,
        app_config,
        config_path,
        allowed_workspaces,
        store,
        executor,
        runs: Mutex::new(HashMap::new()),
        downloads: Mutex::new(DownloadRegistry::with_capacity(200)),
        login_limiter: Mutex::new(LoginRateLimiter::default()),
    });

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    // v0.5.83 (Cacat 3): bila server dihentikan saat ada run web aktif,
                    // tutup setiap run yang belum tuntas secara jujur dengan penutup sintetis
                    // `[RUN_ENDED_ABNORMALLY]` di SQLite & frame SSE agar log tidak berakhir sunyi.
                    let active_unfinished: Vec<Arc<ActiveRun>> = state
                        .runs
                        .lock()
                        .ok()
                        .map(|mut runs| {
                            runs.drain()
                                .map(|(_, r)| r)
                                .filter(|r| !r.snap.lock().map(|s| s.finished).unwrap_or(true))
                                .collect()
                        })
                        .unwrap_or_default();
                    for ar in active_unfinished {
                        ar.abort_exec.abort();
                        if let Ok(mut g) = ar.abort_coord.lock() {
                            if let Some(h) = g.take() {
                                h.abort();
                            }
                        }
                        let dur = ar.started_instant.elapsed().as_millis() as u64;
                        let (sid_opt, partial_text, reasoning, closed_tools, files_acc, improvements_acc) =
                            if let Ok(mut s) = ar.snap.lock() {
                                for ev in s.tool_events.iter_mut() {
                                    if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                                        ev["status"] = json!("error");
                                        ev["summary"] = json!("Server Selen Web dihentikan saat run berlangsung");
                                    }
                                }
                                (
                                    s.session_id.clone(),
                                    s.text.clone(),
                                    s.reasoning.clone(),
                                    s.tool_events.clone(),
                                    s.files.clone(),
                                    s.improvements.clone(),
                                )
                            } else {
                                (None, String::new(), String::new(), Vec::new(), Vec::new(), Vec::new())
                            };
                        let am = persist_abnormal_web_run_close(
                            &state.store,
                            &ar,
                            sid_opt.as_deref(),
                            &partial_text,
                            &reasoning,
                            &closed_tools,
                            &improvements_acc,
                            &files_acc,
                            dur,
                            false,
                            "server Selen Web dihentikan saat run masih berlangsung",
                        );
                        let mut payload = json!({
                            "type": "error",
                            "runId": ar.run_id,
                            "abnormalEnd": true,
                            "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
                            "durationMs": dur,
                            "message": "Server Selen Web dihentikan saat run masih berlangsung.",
                            "assistantMessage": am
                        });
                        if let Some(sid) = sid_opt.as_deref().filter(|x| !x.is_empty()) {
                            payload["sessionId"] = json!(sid);
                            payload["dbSessionId"] = json!(sid);
                        }
                        if let Ok(mut s) = ar.snap.lock() {
                            s.seq += 1;
                            s.finished = true;
                            s.approvals.clear();
                            s.asks.clear();
                            let f = BroadcastFrame {
                                seq: s.seq,
                                event: "error".into(),
                                payload,
                                terminal: true,
                            };
                            s.done_frame = Some(f.clone());
                            let _ = ar.tx.send(f);
                        }
                    }
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((mut stream, peer_addr)) = accepted else { continue; };
                    let st = Arc::clone(&state);
                    tokio::spawn(async move {
                        let req = match read_http_request_checked(&mut stream, peer_addr).await {
                            Ok(Some(r)) => r,
                            Err(HttpReadError::PayloadTooLarge { limit }) => {
                                let resp = HttpResponse::json_status(
                                    413,
                                    "Payload Too Large",
                                    &json!({
                                        "error": format!("Ukuran body melebihi batas maksimal ({} byte).", limit),
                                        "code": "PAYLOAD_TOO_LARGE",
                                        "limitBytes": limit
                                    }),
                                );
                                let _ = resp.write_to(&mut stream).await;
                                return;
                            }
                            _ => return,
                        };
                        handle_connection(req, &mut stream, st).await;
                    });
                }
            }
        }
    });

    Ok(WebServerHandle {
        addr,
        shutdown: Some(shutdown_tx),
        join,
    })
}

async fn handle_connection(
    req: HttpRequest,
    stream: &mut tokio::net::TcpStream,
    state: Arc<SharedState>,
) {
    let is_https_remote = is_https_or_remote(req.peer_addr.ip(), &req.headers);
    let is_local = is_direct_localhost(req.peer_addr.ip(), &req.headers);
    let presented_creds = has_presented_credentials(&req.headers);

    // Audit S2: lindungi juga jalur tebak Bearer/Cookie dari brute-force (bukan hanya /api/auth/login).
    if !is_local && presented_creds && req.path != "/api/auth/login" && req.path != "/api/auth/logout" {
        let ip_key = client_rate_limit_key(&req);
        let locked_retry = state
            .login_limiter
            .lock()
            .ok()
            .and_then(|mut lim| lim.check_locked(&ip_key, Instant::now()));
        if let Some(retry_secs) = locked_retry {
            let resp = HttpResponse::json_status(
                429,
                "Too Many Requests",
                &json!({
                    "error": format!("Terlalu banyak percobaan autentikasi gagal. Coba lagi dalam {retry_secs} detik."),
                    "code": "RATE_LIMITED",
                    "retryAfterSecs": retry_secs
                }),
            )
            .with_header("Retry-After", retry_secs.to_string())
            .with_hsts(is_https_remote);
            let _ = resp.write_to(stream).await;
            return;
        }
    }

    let decision = evaluate_auth_with_store(
        &req.path,
        req.peer_addr.ip(),
        &req.headers,
        state.cfg.auth_token.as_deref(),
        &state.store,
    );
    match decision {
        AuthDecision::DenyUnconfigured403 => {
            let resp = if req.path.starts_with("/api/") {
                HttpResponse::json_status(
                    403,
                    "Forbidden",
                    &json!({
                        "error": "Akses non-localhost diblokir karena SELEN_WEBUI_TOKEN belum diatur."
                    }),
                )
            } else {
                HttpResponse::forbidden_html(
                    "<h1>403 Forbidden</h1><p>Akses non-localhost diblokir: set <code>SELEN_WEBUI_TOKEN</code> terlebih dahulu.</p>",
                )
            }
            .with_hsts(is_https_remote);
            let _ = resp.write_to(stream).await;
            return;
        }
        AuthDecision::UnauthorizedApi401 => {
            if !is_local && presented_creds {
                let ip_key = client_rate_limit_key(&req);
                if let Ok(mut lim) = state.login_limiter.lock() {
                    lim.record_failure(&ip_key, Instant::now());
                }
            }
            let resp = HttpResponse::json_status(
                401,
                "Unauthorized",
                &json!({"error": "Autentikasi diperlukan."}),
            )
            .with_hsts(is_https_remote);
            let _ = resp.write_to(stream).await;
            return;
        }
        AuthDecision::RedirectLogin303 => {
            if !is_local && presented_creds {
                let ip_key = client_rate_limit_key(&req);
                if let Ok(mut lim) = state.login_limiter.lock() {
                    lim.record_failure(&ip_key, Instant::now());
                }
            }
            let next = if req.path.starts_with('/') {
                req.path.as_str()
            } else {
                "/"
            };
            let loc = format!("/login?next={}", percent_encode_simple(next));
            let _ = HttpResponse::redirect(&loc)
                .with_hsts(is_https_remote)
                .write_to(stream)
                .await;
            return;
        }
        AuthDecision::AllowLocalhost
        | AuthDecision::AllowAuthenticated
        | AuthDecision::AllowPublicAsset => {}
    }

    if let Err(msg) = check_csrf_origin(&req.method, &req.path, &req.headers) {
        let resp = HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "CSRF_ORIGIN_MISMATCH"}),
        )
        .with_hsts(is_https_remote);
        let _ = resp.write_to(stream).await;
        return;
    }

    if req.method == "POST" && req.path == "/api/chat/stream" {
        handle_chat_stream(req, stream, state).await;
        return;
    }

    if req.method == "GET"
        && req.path.starts_with("/api/runs/")
        && req.path.ends_with("/stream")
    {
        let run_id = req
            .path
            .trim_start_matches("/api/runs/")
            .trim_end_matches("/stream")
            .to_string();
        handle_run_reattach_stream(&run_id, stream, state).await;
        return;
    }

    if req.method == "GET" && req.path == "/api/models" {
        let resp = handle_get_models(&req, &state)
            .await
            .with_hsts(is_https_remote);
        let _ = resp.write_to(stream).await;
        return;
    }

    let resp = route_request(&req, &state).with_hsts(is_https_remote);
    let _ = resp.write_to(stream).await;
}

fn route_request(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/login") => HttpResponse::ok_html(STANDALONE_LOGIN_HTML),
        ("GET", "/api/auth/me") => handle_auth_me(req, state),
        ("GET", "/api/auth/status") => {
            let info = build_auth_status_with_store(
                req.peer_addr.ip(),
                &req.headers,
                state.cfg.auth_token.as_deref(),
                &state.store,
            );
            HttpResponse::ok_json(&serde_json::to_value(info).unwrap_or_else(|_| json!({})))
        }
        ("POST", "/api/auth/login") => handle_login(req, state),
        ("POST", "/api/auth/logout") => handle_logout(req, state),
        ("GET", "/api/status") => handle_status(req, state),
        ("GET", "/api/commands") => handle_list_custom_commands(req, state),
        ("POST", "/api/command") => handle_web_command(req, state),
        ("POST", "/api/models") => handle_post_models(req, state),
        ("GET", "/api/providers") => handle_get_providers(state),
        ("POST", "/api/providers") => handle_post_providers(req, state),
        ("POST", "/api/uploads") => handle_post_upload(req, state),
        ("GET", "/api/files/download") => handle_file_download(req, state),
        ("GET", "/api/runs/active") => handle_active_runs(req, state),
        ("GET", "/api/sessions/search") => handle_search_sessions(req, state),
        ("GET", "/api/sessions") => handle_list_sessions(req, state),
        ("POST", "/api/sessions/new") => handle_new_session(req, state),
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/rename") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/rename")
                .trim();
            handle_rename_session(req, id, state)
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/delete") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/delete")
                .trim();
            handle_delete_session(id, state)
        }
        ("DELETE", p) if p.starts_with("/api/sessions/") => {
            let id = p.trim_start_matches("/api/sessions/").trim();
            handle_delete_session(id, state)
        }
        ("GET", p) if p.starts_with("/api/sessions/") && p.ends_with("/export") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/export")
                .trim();
            handle_export_session_md(id, state)
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/fork") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/fork")
                .trim();
            handle_fork_session(req, id, state)
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/rewind") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/rewind")
                .trim();
            handle_rewind_session(req, id, state)
        }
        ("GET", p) if p.starts_with("/api/sessions/") && p.ends_with("/changes") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/changes")
                .trim();
            handle_session_run_changes(id, state)
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/restore") => {
            let id = p
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/restore")
                .trim();
            handle_session_restore(id, state)
        }
        ("GET", p) if p.starts_with("/api/sessions/") => {
            let id = p.trim_start_matches("/api/sessions/").trim();
            handle_session_detail(id, state)
        }
        ("GET", p) if p.starts_with("/api/runs/") && p.ends_with("/changes") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/changes")
                .trim();
            handle_run_changes(run_id, state)
        }
        ("GET", p) if p.starts_with("/api/runs/") && p.ends_with("/diff") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/diff")
                .trim();
            handle_run_file_diff(req, run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/restore") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/restore")
                .trim();
            handle_run_restore(run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/approve") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/approve");
            handle_approve(req, run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/ask") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/ask");
            handle_ask_answer(req, run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/steer") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/steer");
            handle_steer(req, run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/cancel") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/cancel");
            handle_cancel(run_id, state)
        }
        ("GET", p) if !p.starts_with("/api/") => serve_spa_route(state.cfg.ui_dir.as_deref(), p),
        _ => HttpResponse::not_found(),
    }
}

fn serve_spa_route(ui_dir: Option<&Path>, path: &str) -> HttpResponse {
    let clean = if path == "/" || path.is_empty() {
        "/index.html"
    } else {
        path
    };
    let rel = clean.trim_start_matches('/');

    // 1. Cek --ui-dir eksternal terlebih dahulu bila disediakan
    if let Some(dir) = ui_dir {
        if let Some(resp) = try_serve_ui_dir_file(dir, rel) {
            return resp;
        }
    }

    // 2. Cari berkas persis di bundel SvelteKit SPA tertanam (`assets/webui-spa.bin`)
    if let Some(bytes) = ui_assets::lookup_embedded(clean) {
        let (ctype, cache) = guess_mime_and_cache(clean);
        return HttpResponse::ok_bytes(ctype, bytes.to_vec(), cache);
    }

    // 3. Fallback SPA (`/login`, route klien tanpa ekstensi file) -> sajikan `/index.html`
    let has_ext = rel
        .rsplit('/')
        .next()
        .map(|seg| seg.contains('.'))
        .unwrap_or(false);
    if !has_ext {
        if let Some(dir) = ui_dir {
            if let Some(resp) = try_serve_ui_dir_file(dir, "index.html") {
                return resp;
            }
        }
        if let Some(index_bytes) = ui_assets::lookup_embedded("/index.html") {
            return HttpResponse::ok_bytes(
                "text/html; charset=utf-8",
                index_bytes.to_vec(),
                "no-cache, no-store, must-revalidate",
            );
        }
        return HttpResponse::ok_html(ui_assets::FALLBACK_INDEX_HTML);
    }

    HttpResponse::not_found()
}

fn provider_has_api_key(pcfg: &ProviderCfg) -> bool {
    if pcfg
        .api_key
        .as_deref()
        .map(|k| !k.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    let env_name = pcfg.api_key_env.trim();
    if !env_name.is_empty() {
        if let Ok(v) = std::env::var(env_name) {
            if !v.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

fn resolve_provider_api_key(pcfg: &ProviderCfg) -> Option<String> {
    if let Some(k) = pcfg.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(k.to_string());
    }
    let env_name = pcfg.api_key_env.trim();
    if !env_name.is_empty() {
        if let Ok(v) = std::env::var(env_name) {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn provider_summary_json(name: &str, pcfg: &ProviderCfg) -> Value {
    let mut saved = pcfg.models.clone();
    if !pcfg.model.trim().is_empty()
        && pcfg.model != "(belum diatur)"
        && !saved.iter().any(|m| m == &pcfg.model)
    {
        saved.insert(0, pcfg.model.clone());
    }
    json!({
        "name": name,
        "kind": pcfg.kind,
        "baseUrl": pcfg.base_url.clone().unwrap_or_default(),
        "model": pcfg.model,
        "savedModels": saved,
        "apiKeyEnv": pcfg.api_key_env,
        "hasApiKey": provider_has_api_key(pcfg)
    })
}

fn build_models_snapshot_json(
    cfg: &Config,
    target_provider_opt: Option<&str>,
    catalog_models: Option<Vec<Value>>,
    catalog_source: Option<&str>,
    catalog_error: Option<String>,
) -> Value {
    let mut names: Vec<String> = cfg.providers.keys().cloned().collect();
    names.sort();
    let active_provider = if !cfg.default_provider.trim().is_empty()
        && cfg.providers.contains_key(&cfg.default_provider)
    {
        cfg.default_provider.clone()
    } else {
        names.first().cloned().unwrap_or_default()
    };
    let active_model = cfg
        .providers
        .get(&active_provider)
        .map(|p| p.model.clone())
        .unwrap_or_default();
    let target_provider = target_provider_opt
        .map(str::trim)
        .filter(|s| !s.is_empty() && cfg.providers.contains_key(*s))
        .map(str::to_string)
        .unwrap_or_else(|| active_provider.clone());

    let providers: Vec<Value> = names
        .iter()
        .filter_map(|n| cfg.providers.get(n).map(|p| provider_summary_json(n, p)))
        .collect();

    let saved_models: Vec<Value> = cfg
        .providers
        .get(&target_provider)
        .map(|pcfg| {
            let mut list: Vec<String> = pcfg.models.clone();
            if !pcfg.model.trim().is_empty()
                && pcfg.model != "(belum diatur)"
                && !list.iter().any(|m| m == &pcfg.model)
            {
                list.insert(0, pcfg.model.clone());
            }
            list.into_iter()
                .map(|m| {
                    let is_def = target_provider == active_provider && m == active_model;
                    json!({
                        "id": m,
                        "label": short_model_label(&m),
                        "provider": target_provider,
                        "model": m,
                        "isDefault": is_def
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut obj = json!({
        "activeProvider": active_provider,
        "activeModel": active_model,
        "targetProvider": target_provider,
        "providers": providers,
        "savedModels": saved_models
    });
    if let Some(cat) = catalog_models {
        obj["catalogModels"] = Value::Array(cat);
    }
    if let Some(src) = catalog_source {
        obj["catalogSource"] = Value::String(src.to_string());
    }
    if let Some(err) = catalog_error {
        obj["catalogError"] = Value::String(err);
    }
    obj
}

fn short_model_label(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    tail.strip_prefix("gemini-4-")
        .or_else(|| tail.strip_prefix("gemini-"))
        .unwrap_or(tail)
        .to_string()
}

fn effective_active_provider_model(state: &SharedState) -> (String, String) {
    if let Ok(cfg) = state.app_config.lock() {
        let prov = if !cfg.default_provider.trim().is_empty()
            && cfg.providers.contains_key(&cfg.default_provider)
        {
            cfg.default_provider.clone()
        } else {
            state.cfg.active_provider.clone()
        };
        let model = cfg
            .providers
            .get(&prov)
            .map(|p| p.model.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| state.cfg.active_model.clone());
        return (prov, model);
    }
    (state.cfg.active_provider.clone(), state.cfg.active_model.clone())
}

fn persist_app_config(state: &SharedState, cfg: &Config) -> Result<()> {
    if let Some(path) = &state.config_path {
        config::save_to(cfg, path)?;
    }
    Ok(())
}

async fn handle_get_models(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let target_prov = req
        .query
        .get("provider")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let include_catalog = matches!(
        req.query.get("catalog").map(|s| s.as_str()),
        Some("1" | "true")
    );

    let cfg_snap = state
        .app_config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Config::empty());

    if !include_catalog {
        return HttpResponse::ok_json(&build_models_snapshot_json(
            &cfg_snap,
            target_prov.as_deref(),
            None,
            None,
            None,
        ));
    }

    let eff_prov = target_prov
        .clone()
        .filter(|p| cfg_snap.providers.contains_key(p))
        .unwrap_or_else(|| cfg_snap.default_provider.clone());
    let mut catalog: Vec<Value> = Vec::new();
    let mut source = "fallback";
    let mut err_msg: Option<String> = None;

    if let Some(pcfg) = cfg_snap.providers.get(&eff_prov) {
        if pcfg.kind == "openai" {
            if let (Some(base_url), Some(key)) =
                (pcfg.base_url.as_deref(), resolve_provider_api_key(pcfg))
            {
                match fetch_models_with_context(base_url, &key).await {
                    Ok(remote) if !remote.is_empty() => {
                        source = "live";
                        catalog = remote
                            .into_iter()
                            .map(|(id, _)| {
                                json!({
                                    "id": id,
                                    "label": short_model_label(&id),
                                    "provider": eff_prov,
                                    "model": id,
                                    "isDefault": id == pcfg.model
                                })
                            })
                            .collect();
                    }
                    Ok(_) => {
                        err_msg = Some("Endpoint /models mengembalikan daftar kosong.".into());
                    }
                    Err(e) => {
                        err_msg = Some(format!("Gagal memuat katalog /models: {e}"));
                    }
                }
            }
        }
    }
    if catalog.is_empty() {
        let (_, eff_active_model) = effective_active_provider_model(state);
        for m in &state.cfg.models {
            catalog.push(json!({
                "id": m.id,
                "label": short_model_label(&m.id),
                "provider": eff_prov,
                "model": m.id,
                "isDefault": m.id == eff_active_model
            }));
        }
    }

    HttpResponse::ok_json(&build_models_snapshot_json(
        &cfg_snap,
        Some(&eff_prov),
        Some(catalog),
        Some(source),
        err_msg,
    ))
}

#[derive(Deserialize)]
struct ModelsPostBody {
    action: String,
    #[serde(default)]
    provider: Option<String>,
    model: String,
    #[serde(default, alias = "sessionId")]
    session_id: Option<String>,
}

fn handle_post_models(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let body: ModelsPostBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Payload JSON tidak valid"}),
            );
        }
    };
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Model ID wajib diisi"}),
        );
    }

    let mut cfg = match state.app_config.lock() {
        Ok(g) => g,
        Err(_) => {
            return HttpResponse::json_status(
                500,
                "Internal Server Error",
                &json!({"error": "Config lock gagal"}),
            );
        }
    };
    let target_prov = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| cfg.default_provider.clone());
    let Some(pcfg) = cfg.providers.get_mut(&target_prov) else {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": format!("Provider '{target_prov}' tidak ditemukan")}),
        );
    };

    match body.action.trim() {
        "select" => {
            pcfg.model = model.clone();
            if !pcfg.models.iter().any(|m| m == &model) {
                pcfg.models.push(model.clone());
            }
            cfg.default_provider = target_prov.clone();
            if let Some(sid) = body
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with("draft-"))
            {
                let _ = state.store.update_session_provider(sid, &target_prov, &model);
            }
        }
        "save" => {
            if !pcfg.models.iter().any(|m| m == &model) {
                pcfg.models.push(model);
            }
        }
        "remove" => {
            pcfg.models.retain(|m| m != &model);
        }
        _ => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Action tidak valid (gunakan select, save, atau remove)"}),
            );
        }
    }

    if let Err(e) = persist_app_config(state, &cfg) {
        return HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal menyimpan config: {e}")}),
        );
    }

    HttpResponse::ok_json(&build_models_snapshot_json(
        &cfg,
        Some(&target_prov),
        None,
        None,
        None,
    ))
}

fn handle_get_providers(state: &SharedState) -> HttpResponse {
    let cfg = state
        .app_config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Config::empty());
    let snap = build_models_snapshot_json(&cfg, None, None, None, None);
    HttpResponse::ok_json(&json!({
        "activeProvider": snap["activeProvider"],
        "activeModel": snap["activeModel"],
        "providers": snap["providers"]
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProvidersPostBody {
    action: String,
    name: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: bool,
    #[serde(default)]
    set_active: bool,
}

fn handle_post_providers(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let body: ProvidersPostBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Payload JSON tidak valid"}),
            );
        }
    };
    let name = body.name.trim().to_string();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Nama provider tidak valid (hanya huruf/angka/-/_)."}),
        );
    }

    let mut cfg = match state.app_config.lock() {
        Ok(g) => g,
        Err(_) => {
            return HttpResponse::json_status(
                500,
                "Internal Server Error",
                &json!({"error": "Config lock gagal"}),
            );
        }
    };

    match body.action.trim() {
        "select" => {
            if !cfg.providers.contains_key(&name) {
                return HttpResponse::json_status(
                    400,
                    "Bad Request",
                    &json!({"error": format!("Provider '{name}' tidak ditemukan")}),
                );
            }
            cfg.default_provider = name.clone();
        }
        "upsert" => {
            let kind = body
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|k| matches!(*k, "openai" | "anthropic" | "gemini"))
                .unwrap_or("openai")
                .to_string();
            let base_url = body
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let existing = cfg.providers.get(&name).cloned();
            let model = body
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| existing.as_ref().map(|e| e.model.clone()))
                .unwrap_or_default();
            let api_key_env = body
                .api_key_env
                .as_deref()
                .map(str::trim)
                .map(str::to_string)
                .or_else(|| existing.as_ref().map(|e| e.api_key_env.clone()))
                .unwrap_or_default();
            let api_key = if body.clear_api_key {
                None
            } else if let Some(k) = body
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(k.to_string())
            } else {
                existing.as_ref().and_then(|e| e.api_key.clone())
            };
            let mut models = existing
                .as_ref()
                .map(|e| e.models.clone())
                .unwrap_or_default();
            if !model.is_empty() && !models.iter().any(|m| m == &model) {
                models.insert(0, model.clone());
            }
            cfg.providers.insert(
                name.clone(),
                ProviderCfg {
                    kind,
                    base_url,
                    model,
                    models,
                    api_key_env,
                    api_key,
                    price_in: existing.as_ref().and_then(|e| e.price_in),
                    price_out: existing.as_ref().and_then(|e| e.price_out),
                    context_limit: existing.as_ref().and_then(|e| e.context_limit),
                    fallback: existing.map(|e| e.fallback).unwrap_or_default(),
                },
            );
            if body.set_active || cfg.default_provider.trim().is_empty() {
                cfg.default_provider = name.clone();
            }
        }
        "delete" => {
            if cfg.providers.len() <= 1 {
                return HttpResponse::json_status(
                    400,
                    "Bad Request",
                    &json!({"error": "Minimal 1 provider harus dipertahankan."}),
                );
            }
            cfg.providers.remove(&name);
            if cfg.default_provider == name {
                if let Some(first) = cfg.providers.keys().next().cloned() {
                    cfg.default_provider = first;
                }
            }
        }
        _ => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Action tidak valid (gunakan select, upsert, atau delete)"}),
            );
        }
    }

    if let Err(e) = persist_app_config(state, &cfg) {
        return HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal menyimpan provider: {e}")}),
        );
    }

    let target = if cfg.providers.contains_key(&name) {
        name
    } else {
        cfg.default_provider.clone()
    };
    HttpResponse::ok_json(&build_models_snapshot_json(
        &cfg,
        Some(&target),
        None,
        None,
        None,
    ))
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

fn handle_auth_me(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let info = build_auth_status_with_store(
        req.peer_addr.ip(),
        &req.headers,
        state.cfg.auth_token.as_deref(),
        &state.store,
    );
    let mut val = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
    if info.authenticated {
        HttpResponse::ok_json(&val)
    } else if !info.is_localhost && !info.configured {
        val["error"] = json!("SELEN_WEBUI_TOKEN belum diatur di server.");
        HttpResponse::json_status(403, "Forbidden", &val)
    } else {
        if !info.is_localhost && has_presented_credentials(&req.headers) {
            let ip_key = client_rate_limit_key(req);
            if let Ok(mut lim) = state.login_limiter.lock() {
                lim.record_failure(&ip_key, Instant::now());
            }
        }
        val["error"] = json!("Autentikasi diperlukan.");
        HttpResponse::json_status(401, "Unauthorized", &val)
    }
}

fn handle_logout(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    if let Some(cookie) = extract_cookie(&req.headers, AUTH_COOKIE_NAME) {
        let c_hash = session_cookie_hash(&cookie);
        let _ = state.store.revoke_web_auth_session(&c_hash);
    }
    let secure = is_https_or_remote(req.peer_addr.ip(), &req.headers);
    HttpResponse::ok_json(&json!({"ok": true}))
        .with_header("Set-Cookie", build_logout_cookie_for(secure))
}

fn handle_login(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let Some(expected) = state
        .cfg
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": "SELEN_WEBUI_TOKEN belum diatur di server."}),
        );
    };
    let ip_key = client_rate_limit_key(req);
    let now = Instant::now();
    if let Ok(mut lim) = state.login_limiter.lock() {
        if let Some(retry_secs) = lim.check_locked(&ip_key, now) {
            return HttpResponse::json_status(
                429,
                "Too Many Requests",
                &json!({
                    "error": format!("Terlalu banyak percobaan login gagal. Coba lagi dalam {retry_secs} detik."),
                    "code": "RATE_LIMITED",
                    "retryAfterSecs": retry_secs
                }),
            )
            .with_header("Retry-After", retry_secs.to_string());
        }
    }
    let parsed: LoginBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON tidak valid."}),
            );
        }
    };
    if !constant_time_eq(parsed.token.trim(), expected) {
        if let Ok(mut lim) = state.login_limiter.lock() {
            lim.record_failure(&ip_key, now);
        }
        return HttpResponse::json_status(
            401,
            "Unauthorized",
            &json!({"error": "Token tidak valid."}),
        );
    }
    if let Ok(mut lim) = state.login_limiter.lock() {
        lim.clear(&ip_key);
    }
    // Audit S1: terbitkan ID sesi acak 256-bit (BUKAN token master!), simpan hanya hash SHA-256
    // di SQLite `web_auth_sessions` agar logout & rotasi token langsung mencabut sesi lama.
    let session_id = generate_random_token_hex();
    let c_hash = session_cookie_hash(&session_id);
    let t_gen = token_generation_hash(expected);
    if let Err(e) = state
        .store
        .create_web_auth_session(&c_hash, &t_gen, AUTH_SESSION_TTL_SECS)
    {
        return HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal membuat sesi login: {e}")}),
        );
    }
    let secure = is_https_or_remote(req.peer_addr.ip(), &req.headers);
    HttpResponse::ok_json(&json!({"ok": true, "authenticated": true}))
        .with_header("Set-Cookie", build_login_cookie(&session_id, secure))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebCommandBody {
    command: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    cache_rem_secs: Option<u64>,
}

/// Tangani slash command `/` di Web UI tanpa memanggil LLM (0 token, ala Telegram/TUI, v0.5.53):
/// `/help`, `/think [auto|low|medium|high|off]`, `/rewind [n]`, `/fork [judul]`,
/// `/model [nama]`, `/usage`, `/status` / `/cache`, `/new`, `/plan`.
fn handle_web_command(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let body: WebCommandBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON perintah tidak valid."}),
            );
        }
    };
    execute_web_command_body(&body, state)
}

fn execute_web_command_body(body: &WebCommandBody, state: &SharedState) -> HttpResponse {
    let raw = body.command.trim();
    if !raw.starts_with('/') {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Perintah harus diawali '/'."}),
        );
    }
    let mut parts = raw.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let clean_sid = body
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("draft-"));

    match head.as_str() {
        "/help" | "/?" => {
            let reply = "\
**Perintah Web UI SelenCode (`/`):**
- `/think [auto|low|medium|high|off]` — atur tingkat penalaran model reasoning
- `/undo` — pulihkan berkas disk dari checkpoint giliran terakhir (0 token)
- `/rewind [n]` — mundurkan `n` giliran terakhir pada riwayat chat (default `1`)
- `/fork [judul]` — buat cabang sesi baru dari titik percakapan saat ini
- `/rename <judul>` — ubah judul sesi aktif saat ini (0 token)
- `/export` — unduh transkrip sesi aktif sebagai berkas Markdown `.md`
- `/diff` — lihat ringkasan `git diff` & perubahan berkas di workspace aktif
- `/compact` — kompres konteks sesi secara deterministik untuk hemat token (0 token)
- `/skills` — lihat daftar skill terpasang di workspace & direktori pengguna
- `/memory` — lihat catatan memori & profil persisten yang tersimpan
- `/commands` — lihat daftar perintah kustom (`.selencode/commands/*.md`)
- `/model [id_atau_nomor]` — lihat daftar model tersimpan atau ganti model aktif
- `/usage` — ringkasan token, Cache Hit %, dan rincian per model sesi ini
- `/status` atau `/cache` — status model, `reasoning_effort`, checkpoint `/undo`, & TTL cache
- `/plan` — aktifkan / matikan mode Plan (baca-saja)
- `/todo` — lihat progres checklist rencana aktif sesi ini secara instan (0 token LLM)
- `/new` — mulai sesi percakapan baru yang bersih";
            HttpResponse::ok_json(&json!({ "ok": true, "command": "/help", "reply": reply }))
        }
        "/think" | "/reasoning" => {
            let Ok(mut cfg) = state.app_config.lock() else {
                return HttpResponse::json_status(500, "Internal Server Error", &json!({"error": "Config lock gagal"}));
            };
            if let Some(a) = arg {
                let low = a.to_ascii_lowercase();
                let next = match low.as_str() {
                    "auto" | "default" | "off" | "none" | "reset" => None,
                    "low" | "l" => Some("low".to_string()),
                    "medium" | "med" | "m" => Some("medium".to_string()),
                    "high" | "h" => Some("high".to_string()),
                    _ => {
                        return HttpResponse::ok_json(&json!({
                            "ok": false,
                            "command": "/think",
                            "reply": format!("Nilai `/think` tidak dikenal: `{a}`. Gunakan: `auto`, `low`, `medium`, `high`, atau `off`.")
                        }));
                    }
                };
                cfg.agent.reasoning_effort = next.clone();
                let _ = persist_app_config(state, &cfg);
                let eff_label = next.as_deref().unwrap_or("auto");
                HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/think",
                    "reasoningEffort": eff_label,
                    "reply": format!("Tingkat penalaran (`reasoning_effort`) diubah ke **`{eff_label}`** (tersimpan & langsung aktif untuk giliran berikutnya).")
                }))
            } else {
                let cur = cfg.agent.reasoning_effort.as_deref().unwrap_or("auto");
                HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/think",
                    "reasoningEffort": cur,
                    "reply": format!("Tingkat penalaran aktif: **`{cur}`**.\nUbah lewat `/think low`, `/think medium`, `/think high`, atau `/think auto`.")
                }))
            }
        }
        "/rewind" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rewind",
                    "reply": "Belum ada sesi tersimpan untuk dimundurkan."
                }));
            };
            let steps: usize = match arg {
                None => 1,
                Some(s) => match s.parse::<usize>().ok().filter(|&n| n >= 1) {
                    Some(n) => n,
                    None => {
                        return HttpResponse::ok_json(&json!({
                            "ok": false,
                            "command": "/rewind",
                            "reply": "Argumen `/rewind` harus bilangan bulat >= 1 (mis. `/rewind 1` atau `/rewind 2`)."
                        }));
                    }
                },
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rewind",
                    "reply": "Sesi tidak ditemukan."
                }));
            };
            if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
            match state.store.rewind_session(sid, steps) {
                Ok(out) if out.removed_messages == 0 => HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/rewind",
                    "reply": "Tidak ada giliran percakapan untuk dimundurkan."
                })),
                Ok(out) => HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/rewind",
                    "reloadSession": true,
                    "refreshSessions": true,
                    "reply": format!(
                        "Percakapan dimundurkan **{} giliran** ({} pesan dihapus, sisa {} giliran).",
                        out.removed_turns, out.removed_messages, out.remaining_turns
                    )
                })),
                Err(e) => HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rewind",
                    "reply": format!("Gagal memundurkan sesi: {e}")
                })),
            }
        }
        "/fork" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/fork",
                    "reply": "Kirim minimal 1 pesan dulu sebelum membuat cabang sesi (`/fork`)."
                }));
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/fork",
                    "reply": "Sesi sumber tidak ditemukan."
                }));
            };
            if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
            match state.store.fork_session(sid, None, arg) {
                Ok((new_id, count, title)) => HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/fork",
                    "switchSessionId": new_id,
                    "refreshSessions": true,
                    "reply": format!("Cabang sesi baru dibuat: **{title}** (`{count}` pesan disalin, sesi sumber tetap utuh).")
                })),
                Err(e) => HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/fork",
                    "reply": format!("Gagal membuat cabang sesi: {e}")
                })),
            }
        }
        "/model" => {
            let Ok(mut cfg) = state.app_config.lock() else {
                return HttpResponse::json_status(500, "Internal Server Error", &json!({"error": "Config lock gagal"}));
            };
            let prov = cfg.default_provider.clone();
            let Some(pcfg) = cfg.providers.get_mut(&prov) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/model",
                    "reply": "Provider aktif belum dikonfigurasi."
                }));
            };
            let mut list = pcfg.models.clone();
            if !pcfg.model.trim().is_empty() && !list.iter().any(|m| m == &pcfg.model) {
                list.insert(0, pcfg.model.clone());
            }
            if let Some(target) = arg {
                let picked = if let Ok(idx) = target.parse::<usize>() {
                    if idx >= 1 && idx <= list.len() {
                        Some(list[idx - 1].clone())
                    } else {
                        None
                    }
                } else {
                    list.iter()
                        .find(|m| m.eq_ignore_ascii_case(target))
                        .or_else(|| {
                            let low = target.to_ascii_lowercase();
                            list.iter().find(|m| m.to_ascii_lowercase().contains(&low))
                        })
                        .cloned()
                };
                if let Some(model_id) = picked {
                    pcfg.model = model_id.clone();
                    let _ = persist_app_config(state, &cfg);
                    let snap = build_models_snapshot_json(&cfg, Some(&prov), None, None, None);
                    HttpResponse::ok_json(&json!({
                        "ok": true,
                        "command": "/model",
                        "syncModels": snap,
                        "reply": format!("Model aktif diubah ke **`{model_id}`** (provider `{prov}`).")
                    }))
                } else {
                    HttpResponse::ok_json(&json!({
                        "ok": false,
                        "command": "/model",
                        "reply": format!("Model `{target}` tidak ditemukan di daftar tersimpan `{prov}`. Ketik `/model` untuk melihat nomor & daftar model.")
                    }))
                }
            } else {
                let mut lines = vec![format!("**Model aktif (`{prov}`):** `{}`", pcfg.model)];
                for (i, m) in list.iter().enumerate() {
                    let mark = if *m == pcfg.model { " *(aktif)*" } else { "" };
                    lines.push(format!("{}. `{m}`{mark}", i + 1));
                }
                lines.push("Ganti cepat: `/model <nomor>` atau `/model <nama>`.".to_string());
                HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/model",
                    "reply": lines.join("\n")
                }))
            }
        }
        "/usage" => {
            let sid = clean_sid.unwrap_or("");
            let (sin, sout) = if !sid.is_empty() {
                state.store.total_usage(sid).unwrap_or((0, 0))
            } else {
                (0, 0)
            };
            let (cr, cw) = if !sid.is_empty() {
                state.store.total_cache_usage(sid).unwrap_or((0, 0))
            } else {
                (0, 0)
            };
            let hit_pct = if sin > 0 {
                (cr as f64 * 100.0) / (sin as f64)
            } else {
                0.0
            };
            let by_model = if !sid.is_empty() {
                state.store.usage_by_model(sid).unwrap_or_default()
            } else {
                Vec::new()
            };
            let reply = if sid.is_empty() {
                "Belum ada pemakaian token pada sesi draft ini.".to_string()
            } else {
                let mut lines = vec![
                    "**Pemakaian Token & Prompt Cache Sesi Ini:**".to_string(),
                    format!("- Total Input: `{sin}` token"),
                    format!("- Total Output: `{sout}` token"),
                    format!("- Cache Read (Hemat): `{cr}` token (**{hit_pct:.1}%** cache hit)"),
                    format!("- Cache Write: `{cw}` token"),
                ];
                if !by_model.is_empty() {
                    lines.push(String::new());
                    lines.push("**Rincian per Model:**".to_string());
                    for m in by_model.iter().take(6) {
                        let m_hit = if m.input_tokens > 0 {
                            (m.cache_read_tokens as f64 * 100.0) / (m.input_tokens as f64)
                        } else {
                            0.0
                        };
                        lines.push(format!(
                            "- `{}` ({}×): in `{}` · out `{}` · cache `{}` ({:.1}%)",
                            m.model,
                            m.calls,
                            m.input_tokens,
                            m.output_tokens,
                            m.cache_read_tokens,
                            m_hit
                        ));
                    }
                }
                lines.join("\n")
            };
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/usage",
                "reply": reply
            }))
        }
        "/undo" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/undo",
                    "reply": "Belum ada sesi tersimpan dengan catatan perubahan berkas (`run_changes`) untuk di-undo."
                }));
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/undo",
                    "reply": "Sesi tidak ditemukan."
                }));
            };
            let allowed_ws = match resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                Ok(p) => p,
                Err(msg) => {
                    return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
                }
            };
            // v0.5.83: SATU sumber kebenaran bersama Panel Perubahan Web & CLI/TUI (`run_changes` / `run_change_files`).
            // Tidak lagi membaca `file_checkpoints` lama agar berkas yang dihapus lewat shell bangkit byte-identik
            // dan `restored_at` selalu tercatat.
            match state.store.latest_unrestored_run_changes(sid) {
                Ok(Some(latest_run)) => {
                    match state
                        .store
                        .restore_run_changes(&latest_run.run_id, Some(&allowed_ws))
                    {
                        Ok(rep) => {
                            let remaining = state
                                .store
                                .unrestored_run_changes_count(sid)
                                .unwrap_or(0);
                            let updated_runs = state
                                .store
                                .list_session_run_changes(sid)
                                .unwrap_or_default();
                            let mut parts = Vec::new();
                            if !rep.restored_files.is_empty() {
                                parts.push(format!("dipulihkan: {}", rep.restored_files.join(", ")));
                            }
                            if !rep.recreated_files.is_empty() {
                                parts.push(format!(
                                    "dihidupkan kembali: {}",
                                    rep.recreated_files.join(", ")
                                ));
                            }
                            if !rep.removed_files.is_empty() {
                                parts.push(format!(
                                    "dihapus kembali (berkas baru): {}",
                                    rep.removed_files.join(", ")
                                ));
                            }
                            let short_run: String = rep.run_id.chars().take(8).collect();
                            let summary = if parts.is_empty() {
                                "Folder dipulihkan ke snapshot sebelum run.".to_string()
                            } else {
                                parts.join("\n- ")
                            };
                            HttpResponse::ok_json(&json!({
                                "ok": true,
                                "command": "/undo",
                                "reloadSession": true,
                                "restoredRunId": rep.run_id,
                                "restoredAt": rep.restored_at,
                                "remainingRuns": remaining,
                                "report": rep,
                                "runChanges": updated_runs,
                                "reply": format!(
                                    "**Run `{short_run}` dipulihkan byte-identik (`run_changes`):**\n- {summary}\n- `restored_at`: `{}` · Sisa run belum dipulihkan: `{remaining}`",
                                    rep.restored_at
                                )
                            }))
                        }
                        Err(e) => HttpResponse::ok_json(&json!({
                            "ok": false,
                            "command": "/undo",
                            "reply": format!("Gagal memulihkan perubahan run: {e}")
                        })),
                    }
                }
                Ok(None) => {
                    let already_msg = state
                        .store
                        .latest_session_run_changes(sid)
                        .ok()
                        .flatten()
                        .and_then(|r| {
                            r.restored_at.map(|ts| {
                                let short: String = r.run_id.chars().take(8).collect();
                                format!(
                                    "Tidak ada run baru untuk di-undo — run terakhir (`{short}`) sudah dipulihkan pada `{ts}`."
                                )
                            })
                        })
                        .unwrap_or_else(|| {
                            "Belum ada perubahan berkas (`run_changes`) yang tersimpan pada sesi ini."
                                .to_string()
                        });
                    HttpResponse::ok_json(&json!({
                        "ok": true,
                        "command": "/undo",
                        "reply": already_msg
                    }))
                }
                Err(e) => HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/undo",
                    "reply": format!("Gagal membaca catatan perubahan sesi: {e}")
                })),
            }
        }
        "/diff" => {
            if let Some(sid) = clean_sid {
                if let Ok(Some(run)) = state.store.latest_session_run_changes(sid) {
                    if let Some(target_file) = arg {
                        if let Ok(Some(diff)) = state.store.get_run_file_diff(&run.run_id, target_file) {
                            let body_md = if diff.is_binary {
                                format!(
                                    "**Diff `{}` (`{}` · biner):** {} → {}",
                                    diff.rel_path,
                                    diff.status.as_str(),
                                    crate::run_changes::format_human_bytes(diff.before_size),
                                    crate::run_changes::format_human_bytes(diff.after_size)
                                )
                            } else {
                                format!(
                                    "**Diff `{}` (+{} −{}):**\n```diff\n{}\n```",
                                    diff.rel_path,
                                    diff.added_lines,
                                    diff.removed_lines,
                                    diff.diff.as_deref().unwrap_or("")
                                )
                            };
                            return HttpResponse::ok_json(&json!({
                                "ok": true,
                                "command": "/diff",
                                "reply": body_md
                            }));
                        }
                    }
                    let short_run: String = run.run_id.chars().take(8).collect();
                    let restored_tag = if run.restored_at.is_some() {
                        " *(sudah dipulihkan)*"
                    } else {
                        ""
                    };
                    let mut lines = vec![format!(
                        "**Perubahan Berkas Run `{short_run}`{restored_tag} ({} berkas · +{} −{}):**",
                        run.file_count, run.added_lines, run.removed_lines
                    )];
                    for f in run.files.iter().take(20) {
                        let sym = match f.status {
                            crate::run_changes::FileChangeStatus::Added => "+",
                            crate::run_changes::FileChangeStatus::Modified => "~",
                            crate::run_changes::FileChangeStatus::Deleted => "−",
                        };
                        if f.is_binary {
                            lines.push(format!("- `{sym}` `{}` *(biner)*", f.rel_path));
                        } else {
                            lines.push(format!(
                                "- `{sym}` `{}` (+{} −{})",
                                f.rel_path, f.added_lines, f.removed_lines
                            ));
                        }
                    }
                    lines.push("Ketik `/diff <path>` untuk diff satu berkas, atau `/undo` untuk memulihkan.".into());
                    return HttpResponse::ok_json(&json!({
                        "ok": true,
                        "command": "/diff",
                        "reply": lines.join("\n")
                    }));
                }
            }
            let ws_raw = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    clean_sid
                        .and_then(|sid| state.store.session_by_id(sid).ok().flatten())
                        .map(|s| s.cwd)
                })
                .unwrap_or_else(|| state.cfg.default_workspace.to_string_lossy().to_string());
            let allowed_ws = match resolve_allowed_workspace(&ws_raw, &state.allowed_workspaces) {
                Ok(p) => p,
                Err(msg) => {
                    return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
                }
            };
            let st_out = std::process::Command::new("git")
                .args(["status", "-s"])
                .current_dir(&allowed_ws)
                .output();
            let reply = match st_out {
                Ok(o) if o.status.success() => {
                    let st_txt = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    let diff_out = std::process::Command::new("git")
                        .args(["diff", "--stat"])
                        .current_dir(&allowed_ws)
                        .output()
                        .ok()
                        .filter(|d| d.status.success())
                        .map(|d| String::from_utf8_lossy(&d.stdout).trim().to_string())
                        .unwrap_or_default();
                    let patch_out = std::process::Command::new("git")
                        .args(["diff", "--no-color"])
                        .current_dir(&allowed_ws)
                        .output()
                        .ok()
                        .filter(|d| d.status.success())
                        .map(|d| String::from_utf8_lossy(&d.stdout).to_string())
                        .unwrap_or_default();
                    if st_txt.is_empty() && diff_out.is_empty() {
                        format!("Workspace `{}` bersih (tidak ada perubahan Git belum di-commit).", allowed_ws.display())
                    } else {
                        let mut sections = vec![format!("**Perubahan Workspace (`{}`):**", allowed_ws.display())];
                        if !st_txt.is_empty() {
                            sections.push(format!("```\n{st_txt}\n```"));
                        }
                        if !diff_out.is_empty() {
                            sections.push(format!("**Ringkasan Diff:**\n```\n{diff_out}\n```"));
                        }
                        if !patch_out.trim().is_empty() {
                            let clipped: String = patch_out.chars().take(2800).collect();
                            let suffix = if patch_out.chars().count() > 2800 {
                                "\n... (dipotong 2.800 karakter)"
                            } else {
                                ""
                            };
                            sections.push(format!("```diff\n{clipped}{suffix}\n```"));
                        }
                        sections.join("\n\n")
                    }
                }
                _ => format!(
                    "Workspace `{}` bukan repository Git atau perintah `git` tidak tersedia.",
                    allowed_ws.display()
                ),
            };
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/diff",
                "reply": reply
            }))
        }
        "/skills" => {
            let ws_raw = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    clean_sid
                        .and_then(|sid| state.store.session_by_id(sid).ok().flatten())
                        .map(|s| s.cwd)
                })
                .unwrap_or_else(|| state.cfg.default_workspace.to_string_lossy().to_string());
            let allowed_ws = match resolve_allowed_workspace(&ws_raw, &state.allowed_workspaces) {
                Ok(p) => p,
                Err(msg) => {
                    return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
                }
            };
            let skills = crate::skills::list_skills(&allowed_ws);
            let reply = if skills.is_empty() {
                "Belum ada skill terpasang di workspace maupun direktori pengguna (`.selencode/skills`).".to_string()
            } else {
                let mut lines = vec![format!("**Skills Terpasang ({}):**", skills.len())];
                for sk in skills.iter().take(40) {
                    let desc: String = sk.summary.chars().take(72).collect();
                    lines.push(format!("- `{}` *(scope: {}, kategori: {})* — {}", sk.name, sk.scope, sk.category, desc));
                }
                if skills.len() > 40 {
                    lines.push(format!("... dan {} skill lainnya.", skills.len() - 40));
                }
                lines.join("\n")
            };
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/skills",
                "reply": reply
            }))
        }
        "/memory" => {
            let mem_dir = crate::user_memory::user_memory_dir();
            let mems = crate::user_memory::load_entries_from(
                &mem_dir,
                crate::user_memory::MemoryStoreKind::Memory,
            );
            let profs = crate::user_memory::load_entries_from(
                &mem_dir,
                crate::user_memory::MemoryStoreKind::Profile,
            );
            let ws_raw = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| state.cfg.default_workspace.to_str().unwrap_or(""));
            let legacy = state.store.list_memories(ws_raw, 15).unwrap_or_default();
            let mut lines = vec!["**Memori & Profil Persisten:**".to_string()];
            if profs.is_empty() && mems.is_empty() && legacy.is_empty() {
                lines.push("Belum ada catatan memori atau profil tersimpan.".to_string());
            } else {
                if !profs.is_empty() {
                    lines.push(format!("\n*Profil ({}):*", profs.len()));
                    for (i, p) in profs.iter().take(12).enumerate() {
                        lines.push(format!("{}. {}", i + 1, p));
                    }
                }
                if !mems.is_empty() {
                    lines.push(format!("\n*Memori ({}):*", mems.len()));
                    for (i, m) in mems.iter().take(20).enumerate() {
                        lines.push(format!("{}. {}", i + 1, m));
                    }
                }
                if !legacy.is_empty() {
                    lines.push(format!("\n*Catatan Proyek/Global ({}):*", legacy.len()));
                    for m in legacy.iter().take(12) {
                        lines.push(format!("- [{}] {}", m.category, m.content));
                    }
                }
            }
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/memory",
                "reply": lines.join("\n")
            }))
        }
        "/compact" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/compact",
                    "reply": "Belum ada sesi tersimpan untuk dikompres."
                }));
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/compact",
                    "reply": "Sesi tidak ditemukan."
                }));
            };
            if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
            let msgs = match state.store.load_messages(sid) {
                Ok(m) => m,
                Err(e) => {
                    return HttpResponse::ok_json(&json!({
                        "ok": false,
                        "command": "/compact",
                        "reply": format!("Gagal memuat pesan sesi: {e}")
                    }));
                }
            };
            let before_msgs = msgs.len();
            let before_toks = crate::agent::context::estimate_tokens(&msgs);
            if before_msgs <= 4 {
                return HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/compact",
                    "reply": format!("Konteks sesi masih sangat ringkas ({before_msgs} pesan, ~{before_toks} token) — belum perlu dikompres.")
                }));
            }
            let compacted = crate::agent::context::compact_messages_structured(&msgs);
            let after_msgs = compacted.len();
            let after_toks = crate::agent::context::estimate_tokens(&compacted);
            if after_toks >= before_toks && after_msgs >= before_msgs {
                return HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/compact",
                    "reply": format!("Konteks sudah optimal ({before_msgs} pesan, ~{before_toks} token).")
                }));
            }
            match state.store.replace_session_messages(sid, &compacted) {
                Ok(_) => HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/compact",
                    "reloadSession": true,
                    "refreshSessions": true,
                    "reply": format!(
                        "Konteks sesi dikompres secara deterministik (0 token LLM): **{} → {} pesan** (~{} → ~{} token).",
                        before_msgs, after_msgs, before_toks, after_toks
                    )
                })),
                Err(e) => HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/compact",
                    "reply": format!("Gagal menyimpan hasil kompresi: {e}")
                })),
            }
        }
        "/status" | "/cache" => {
            let cfg = state
                .app_config
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| Config::empty());
            let prov = cfg.default_provider.clone();
            let model = cfg
                .providers
                .get(&prov)
                .map(|p| p.model.clone())
                .unwrap_or_else(|| state.cfg.active_model.clone());
            let eff = cfg.agent.reasoning_effort.as_deref().unwrap_or("auto");
            let cache_str = match body.cache_rem_secs {
                Some(rem) if rem > 0 => format!("hangat — sisa {}m {:02}s (TTL 300 dtk)", rem / 60, rem % 60),
                _ => "dingin / belum disentuh di tab ini (TTL 300 dtk)".to_string(),
            };
            let cwd_disp = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("-");
            let cp_count = clean_sid
                .and_then(|sid| state.store.unrestored_run_changes_count(sid).ok())
                .unwrap_or(0);
            let reply = format!(
                "**Status SelenCode v{}:**\n- Provider / Model: `{prov}` / `{model}`\n- Reasoning Effort (`/think`): `{eff}`\n- Prompt Cache: {cache_str}\n- Snapshot Run (`/undo`): `{cp_count}` run belum dipulihkan\n- Workspace: `{cwd_disp}`",
                env!("CARGO_PKG_VERSION")
            );
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/status",
                "reply": reply
            }))
        }
        "/new" | "/clear" => HttpResponse::ok_json(&json!({
            "ok": true,
            "command": "/new",
            "newSession": true,
            "reply": "Memulai sesi percakapan baru yang bersih."
        })),
        "/todo" => {
            let steps = clean_sid
                .map(|sid| {
                    let raw_msgs = state.store.load_messages(sid).unwrap_or_default();
                    hydrate_session_plan_for_web(&state.store, sid, &raw_msgs)
                })
                .unwrap_or_default();
            let done_cnt = steps.iter().filter(|s| s.status == "done").count();
            let plan_json: Vec<Value> = steps
                .iter()
                .map(|s| json!({ "text": s.text, "status": s.status }))
                .collect();
            let reply = if steps.is_empty() {
                "Belum ada daftar todo/rencana aktif pada sesi ini.".to_string()
            } else {
                let mut lines = vec![format!(
                    "**Daftar Todo Aktif ({done_cnt}/{} selesai):**",
                    steps.len()
                )];
                for s in &steps {
                    lines.push(format!("- `{}` {}", s.marker(), s.text));
                }
                lines.join("\n")
            };
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/todo",
                "plan": plan_json,
                "done": done_cnt,
                "total": steps.len(),
                "reply": reply
            }))
        }
        "/plan" => HttpResponse::ok_json(&json!({
            "ok": true,
            "command": "/plan",
            "togglePlan": true,
            "reply": "Mode Plan diubah."
        })),
        "/rename" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rename",
                    "reply": "Belum ada sesi tersimpan untuk diubah judulnya."
                }));
            };
            let Some(new_title) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rename",
                    "reply": "Sertakan judul baru, contoh: `/rename Audit API Pembayaran`."
                }));
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rename",
                    "reply": "Sesi tidak ditemukan."
                }));
            };
            if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
            let clipped: String = new_title.chars().take(120).collect();
            match state.store.update_session_title(sid, &clipped) {
                Ok(()) => HttpResponse::ok_json(&json!({
                    "ok": true,
                    "command": "/rename",
                    "refreshSessions": true,
                    "renamedTitle": clipped,
                    "reply": format!("Judul sesi diubah menjadi **{clipped}**.")
                })),
                Err(e) => HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/rename",
                    "reply": format!("Gagal mengubah judul sesi: {e}")
                })),
            }
        }
        "/export" => {
            let Some(sid) = clean_sid else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/export",
                    "reply": "Belum ada sesi tersimpan untuk diekspor ke Markdown."
                }));
            };
            let Ok(Some(info)) = state.store.session_by_id(sid) else {
                return HttpResponse::ok_json(&json!({
                    "ok": false,
                    "command": "/export",
                    "reply": "Sesi tidak ditemukan."
                }));
            };
            if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
            let url = format!("/api/sessions/{sid}/export");
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/export",
                "exportUrl": url,
                "reply": format!("Transkrip Markdown siap diunduh: [Unduh Markdown]({url}).")
            }))
        }
        "/commands" => {
            let ws_raw = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    clean_sid
                        .and_then(|sid| state.store.session_by_id(sid).ok().flatten())
                        .map(|s| s.cwd)
                })
                .unwrap_or_else(|| state.cfg.default_workspace.to_string_lossy().to_string());
            let allowed_ws = match resolve_allowed_workspace(&ws_raw, &state.allowed_workspaces) {
                Ok(p) => p,
                Err(msg) => {
                    return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
                }
            };
            let cmds = crate::custom_commands::list_custom_commands(&allowed_ws);
            let reply = if cmds.is_empty() {
                "Belum ada perintah kustom.\nBuat file Markdown di `.selencode/commands/<nama>.md` (atau `~/.selencode/commands/<nama>.md`), lalu panggil dengan `/<nama> [argumen]`.".to_string()
            } else {
                let mut lines = vec![format!("**Perintah Kustom ({}):**", cmds.len())];
                for c in cmds.iter().take(40) {
                    let arg_hint = if c.takes_args { " [argumen]" } else { "" };
                    lines.push(format!("- `/{}{}` *({})* — {}", c.name, arg_hint, c.scope, c.description));
                }
                lines.join("\n")
            };
            HttpResponse::ok_json(&json!({
                "ok": true,
                "command": "/commands",
                "reply": reply
            }))
        }
        other => {
            let ws_raw = body
                .cwd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    clean_sid
                        .and_then(|sid| state.store.session_by_id(sid).ok().flatten())
                        .map(|s| s.cwd)
                })
                .unwrap_or_else(|| state.cfg.default_workspace.to_string_lossy().to_string());
            if let Ok(allowed_ws) = resolve_allowed_workspace(&ws_raw, &state.allowed_workspaces) {
                if let Some(exp) = crate::custom_commands::expand_custom_command(&allowed_ws, raw) {
                    return HttpResponse::ok_json(&json!({
                        "ok": true,
                        "command": format!("/{}", exp.name),
                        "runPrompt": exp.prompt,
                        "reply": format!("Menjalankan perintah kustom `/{}` *({})*.", exp.name, exp.scope)
                    }));
                }
            }
            HttpResponse::ok_json(&json!({
                "ok": false,
                "command": other,
                "reply": format!("Perintah `{other}` tidak dikenal di Web UI. Ketik `/help` atau `/commands` untuk melihat daftar perintah yang tersedia.")
            }))
        }
    }
}

fn handle_status(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let auth = build_auth_status_with_store(
        req.peer_addr.ip(),
        &req.headers,
        state.cfg.auth_token.as_deref(),
        &state.store,
    );
    let all_sessions = state
        .store
        .list_all_sessions_with_counts(500)
        .unwrap_or_default();
    let default_ws = normalize_sandbox_path(&state.cfg.default_workspace)
        .to_string_lossy()
        .to_string();
    let sandbox_count = all_sessions
        .iter()
        .filter(|(s, _, _)| paths_match_workspace(&s.cwd, &default_ws))
        .count();

    let app_cfg = state
        .app_config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Config::empty());
    let snap = build_models_snapshot_json(&app_cfg, None, None, None, None);
    let active_provider = snap["activeProvider"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(state.cfg.active_provider.as_str())
        .to_string();
    let active_model = snap["activeModel"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(state.cfg.active_model.as_str())
        .to_string();
    let key_configured = app_cfg
        .providers
        .get(&active_provider)
        .map(provider_has_api_key)
        .unwrap_or(state.cfg.key_configured)
        || state.cfg.key_configured;
    let models_json = if snap["savedModels"]
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        snap["savedModels"].clone()
    } else {
        json!(state
            .cfg
            .models
            .iter()
            .map(|m| json!({
                "id": m.id,
                "label": short_model_label(&m.id),
                "provider": active_provider,
                "model": m.id,
                "isDefault": m.id == active_model
            }))
            .collect::<Vec<_>>())
    };

    let capabilities = json!({
        "streaming": true,
        "multiSessionDb": true,
        "interactiveApproval": true,
        "planModeFlag": true,
        "cancelRun": true,
        "externalExpose": true,
        "pwa": true,
        "nativeRust": true,
        "fileUpload": true,
        "fileDownload": true,
        "runReattach": true,
        "midTurnSteering": true,
        "reasoningControl": true,
        "sessionFork": true,
        "sessionRewind": true,
        "cacheTtlClock": true,
        "slashCommands": true,
        "sessionSearch": true,
        "sessionManage": true,
        "customCommands": true
    });

    HttpResponse::ok_json(&json!({
        "connected": true,
        "mode": "native-rust-selen-web",
        "binaryPath": std::env::current_exe().ok().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "selen".into()),
        "binaryExists": true,
        "version": env!("CARGO_PKG_VERSION"),
        "sandboxDir": default_ws,
        "dbPath": "selen.db",
        "dbAvailable": true,
        "activeProvider": active_provider,
        "activeModel": active_model,
        "providers": snap["providers"],
        "keyConfigured": key_configured,
        "keyHint": if key_configured { "configured" } else { "" },
        "serverTime": chrono::Utc::now().to_rfc3339(),
        "models": models_json,
        "allowedWorkspaces": state.allowed_workspaces,
        "auth": auth,
        "sqliteSessionCount": all_sessions.len(),
        "sandboxSessionCount": sandbox_count,
        "reasoningEffort": app_cfg.agent.reasoning_effort.as_deref().unwrap_or("auto"),
        "promptCacheTtlSecs": crate::agent::context::PROMPT_CACHE_TTL_SECS,
        "capabilities": capabilities
    }))
}

fn handle_list_sessions(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let raw_scope = req
        .query
        .get("scope")
        .map(|s| s.as_str())
        .unwrap_or("sandbox");
    let is_all = raw_scope == "all";
    let default_ws_canon = normalize_sandbox_path(&state.cfg.default_workspace)
        .to_string_lossy()
        .to_string();
    let (workspace_filter, ws_ref) = if is_all {
        let count_ref = req
            .query
            .get("workspace")
            .filter(|s| !s.trim().is_empty())
            .and_then(|raw_ws| resolve_allowed_workspace(raw_ws, &state.allowed_workspaces).ok())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| default_ws_canon.clone());
        (None, count_ref)
    } else if let Some(raw_ws) = req.query.get("workspace").filter(|s| !s.trim().is_empty()) {
        match resolve_allowed_workspace(raw_ws, &state.allowed_workspaces) {
            Ok(canon) => {
                let s = canon.to_string_lossy().to_string();
                (Some(s.clone()), s)
            }
            Err(msg) => {
                return HttpResponse::json_status(
                    403,
                    "Forbidden",
                    &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
                );
            }
        }
    } else {
        (Some(default_ws_canon.clone()), default_ws_canon.clone())
    };
    let q = req
        .query
        .get("q")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let limit: usize = req
        .query
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(100)
        .clamp(1, 500);

    let all = state
        .store
        .list_all_sessions_with_counts(500)
        .unwrap_or_default();
    let total_count = all.len();
    let ws_count = all
        .iter()
        .filter(|(s, _, _)| paths_match_workspace(&s.cwd, &ws_ref))
        .count();

    let sessions: Vec<Value> = all
        .into_iter()
        .filter(|(s, _, _)| match &workspace_filter {
            Some(ws) => paths_match_workspace(&s.cwd, ws),
            None => true,
        })
        .filter(|(s, _, _)| {
            q.is_empty()
                || s.title.to_ascii_lowercase().contains(&q)
                || s.id.to_ascii_lowercase().contains(&q)
                || s.model.to_ascii_lowercase().contains(&q)
        })
        .take(limit)
        .map(|(s, count, last_ts)| {
            let in_allowed = resolve_allowed_workspace(&s.cwd, &state.allowed_workspaces).is_ok();
            json!({
                "id": s.id,
                "title": s.title,
                "cwd": s.cwd,
                "provider": s.provider,
                "model": s.model,
                "createdAt": s.created_at,
                "updatedAt": last_ts,
                "messageCount": count,
                "source": "sqlite",
                "inSandbox": in_allowed,
                "resumable": in_allowed
            })
        })
        .collect();

    HttpResponse::ok_json(&json!({
        "scope": if is_all { "all" } else { "sandbox" },
        "workspace": workspace_filter,
        "sessions": sessions,
        "counts": {
            "total": total_count,
            "sandbox": ws_count,
            "workspace": ws_count
        }
    }))
}

#[derive(Deserialize, Default)]
struct NewSessionBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

fn handle_new_session(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let body: NewSessionBody = if req.body.is_empty() {
        NewSessionBody::default()
    } else {
        serde_json::from_slice(&req.body).unwrap_or_default()
    };
    let cwd = match body.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match resolve_allowed_workspace(raw, &state.allowed_workspaces) {
            Ok(p) => p,
            Err(msg) => {
                return HttpResponse::json_status(
                    403,
                    "Forbidden",
                    &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
                );
            }
        },
        None => normalize_sandbox_path(&state.cfg.default_workspace),
    };
    let now = chrono::Utc::now().to_rfc3339();
    let app_cfg = state
        .app_config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Config::empty());
    let prov = if !app_cfg.default_provider.is_empty() {
        app_cfg.default_provider.clone()
    } else {
        state.cfg.active_provider.clone()
    };
    let model = app_cfg
        .providers
        .get(&prov)
        .map(|p| p.model.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.cfg.active_model.clone());
    let title = body.title.unwrap_or_default();
    let draft_id = format!("draft-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);

    HttpResponse::ok_json(&json!({
        "ok": true,
        "id": draft_id,
        "cwd": cwd.to_string_lossy(),
        "title": title,
        "session": {
            "id": draft_id,
            "title": title,
            "createdAt": now,
            "updatedAt": now,
            "provider": prov,
            "model": model,
            "planMode": false,
            "approvalMode": "interactive",
            "cwd": cwd.to_string_lossy(),
            "source": "draft",
            "inSandbox": true,
            "resumable": false,
            "messages": [],
            "toolEvents": [],
            "improvements": []
        }
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ForkSessionBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    keep_turns: Option<usize>,
}

fn handle_fork_session(req: &HttpRequest, session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "ID sesi sumber wajib diisi."}),
        );
    }
    let body: ForkSessionBody = if req.body.is_empty() {
        ForkSessionBody::default()
    } else {
        serde_json::from_slice(&req.body).unwrap_or_default()
    };
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Sesi sumber tidak ditemukan."}),
        );
    };
    if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
        );
    }
    match state
        .store
        .fork_session(session_id, body.keep_turns, body.title.as_deref())
    {
        Ok((new_id, message_count, title)) => HttpResponse::ok_json(&json!({
            "ok": true,
            "sessionId": new_id,
            "sourceSessionId": session_id,
            "title": title,
            "messageCount": message_count
        })),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal membuat cabang sesi: {e}")}),
        ),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RewindSessionBody {
    #[serde(default)]
    turns: Option<usize>,
}

fn handle_rewind_session(req: &HttpRequest, session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "ID sesi wajib diisi."}),
        );
    }
    let body: RewindSessionBody = if req.body.is_empty() {
        RewindSessionBody::default()
    } else {
        serde_json::from_slice(&req.body).unwrap_or_default()
    };
    let steps_back = body.turns.unwrap_or(1).max(1);
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Sesi tidak ditemukan."}),
        );
    };
    if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
        );
    }
    match state.store.rewind_session(session_id, steps_back) {
        Ok(outcome) => HttpResponse::ok_json(&json!({
            "ok": true,
            "sessionId": session_id,
            "removedTurns": outcome.removed_turns,
            "removedMessages": outcome.removed_messages,
            "remainingTurns": outcome.remaining_turns,
            "remainingMessages": outcome.remaining_messages
        })),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal memundurkan sesi: {e}")}),
        ),
    }
}

#[derive(Deserialize)]
struct RenameSessionBody {
    title: String,
}

fn handle_list_custom_commands(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let ws_raw = req
        .query
        .get("cwd")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.cfg.default_workspace.to_string_lossy().to_string());
    let allowed_ws = match resolve_allowed_workspace(&ws_raw, &state.allowed_workspaces) {
        Ok(p) => p,
        Err(_) => state.cfg.default_workspace.clone(),
    };
    let cmds = crate::custom_commands::list_custom_commands(&allowed_ws);
    let items: Vec<Value> = cmds
        .into_iter()
        .map(|c| {
            json!({
                "cmd": format!("/{}", c.name),
                "name": c.name,
                "args": if c.takes_args { "[argumen]" } else { "" },
                "desc": c.description,
                "scope": c.scope,
                "autoSubmit": !c.takes_args,
                "custom": true
            })
        })
        .collect();
    HttpResponse::ok_json(&json!({ "commands": items }))
}

fn handle_search_sessions(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let q = req
        .query
        .get("q")
        .map(|s| s.trim())
        .unwrap_or("");
    if q.is_empty() {
        return HttpResponse::ok_json(&json!({ "query": "", "results": [] }));
    }
    let scope = req
        .query
        .get("scope")
        .map(|s| s.as_str())
        .unwrap_or("all");
    let cwd_filter = if scope == "sandbox" {
        let req_cwd = req
            .query
            .get("cwd")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        req_cwd
    } else {
        None
    };

    let mut results: Vec<Value> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    // 1. Cari isi pesan lintas sesi dengan FTS5 (0 token LLM)
    if let Ok(hits) = state.store.search_sessions_fts(q, None, 10) {
        for h in hits {
            if let Ok(Some(info)) = state.store.session_by_id(&h.session_id) {
                if resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces).is_err() {
                    continue;
                }
                if let Some(ref cf) = cwd_filter {
                    let norm_cf = normalize_sandbox_path(Path::new(cf))
                        .to_string_lossy()
                        .to_string();
                    if !paths_match_workspace(&info.cwd, &norm_cf) {
                        continue;
                    }
                }
                if seen_ids.insert(info.id.clone()) {
                    results.push(json!({
                        "id": info.id,
                        "title": info.title,
                        "cwd": info.cwd,
                        "provider": info.provider,
                        "model": info.model,
                        "createdAt": info.created_at,
                        "snippet": h.snippet,
                        "matchedRole": h.role
                    }));
                }
            }
        }
    }

    // 2. Lengkapi dengan kecocokan judul sesi agar pencarian 1-2 kata pendek tetap responsif
    let q_low = q.to_ascii_lowercase();
    if results.len() < 15 {
        if let Ok(all) = state.store.list_all_sessions_with_counts(200) {
            for (info, msg_count, _) in all {
                if results.len() >= 15 {
                    break;
                }
                if seen_ids.contains(&info.id) {
                    continue;
                }
                if resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces).is_err() {
                    continue;
                }
                if let Some(ref cf) = cwd_filter {
                    let norm_cf = normalize_sandbox_path(Path::new(cf))
                        .to_string_lossy()
                        .to_string();
                    if !paths_match_workspace(&info.cwd, &norm_cf) {
                        continue;
                    }
                }
                if info.title.to_ascii_lowercase().contains(&q_low)
                    || info.model.to_ascii_lowercase().contains(&q_low)
                {
                    seen_ids.insert(info.id.clone());
                    results.push(json!({
                        "id": info.id,
                        "title": info.title,
                        "cwd": info.cwd,
                        "provider": info.provider,
                        "model": info.model,
                        "createdAt": info.created_at,
                        "messageCount": msg_count,
                        "snippet": "",
                        "matchedRole": "title"
                    }));
                }
            }
        }
    }

    HttpResponse::ok_json(&json!({ "query": q, "results": results }))
}

fn handle_rename_session(req: &HttpRequest, session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "ID sesi wajib diisi."}),
        );
    }
    let body: RenameSessionBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON rename tidak valid."}),
            );
        }
    };
    let clean_title: String = body.title.trim().chars().take(120).collect();
    if clean_title.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Judul sesi tidak boleh kosong."}),
        );
    }
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Sesi tidak ditemukan."}),
        );
    };
    if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
        );
    }
    match state.store.update_session_title(session_id, &clean_title) {
        Ok(()) => HttpResponse::ok_json(&json!({
            "ok": true,
            "id": session_id,
            "title": clean_title
        })),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal mengubah judul sesi: {e}")}),
        ),
    }
}

fn handle_delete_session(session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "ID sesi wajib diisi."}),
        );
    }
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Sesi tidak ditemukan."}),
        );
    };
    if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
        );
    }
    // Jangan hapus sesi yang sedang aktif streaming agar tidak memutus run berjalan.
    if let Ok(runs) = state.runs.lock() {
        let is_running = runs.values().any(|r| {
            r.snap
                .lock()
                .map(|s| !s.finished && s.session_id.as_deref() == Some(session_id))
                .unwrap_or(false)
        });
        if is_running {
            return HttpResponse::json_status(
                409,
                "Conflict",
                &json!({"error": "Sesi sedang aktif berjalan — hentikan giliran terlebih dahulu sebelum menghapus."}),
            );
        }
    }
    match state.store.delete_session(session_id) {
        Ok(deleted) => HttpResponse::ok_json(&json!({
            "ok": true,
            "id": session_id,
            "deleted": deleted
        })),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": format!("Gagal menghapus sesi: {e}")}),
        ),
    }
}

fn handle_export_session_md(session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.is_empty() {
        return HttpResponse::not_found();
    }
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::not_found();
    };
    if let Err(msg) = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
        );
    }
    let msgs = state.store.load_messages(&info.id).unwrap_or_default();
    let mut md = String::new();
    md.push_str(&format!("# {}\n\n", info.title.trim()));
    md.push_str(&format!("- **Session ID:** `{}`\n", info.id));
    md.push_str(&format!("- **Provider / Model:** `{}` / `{}`\n", info.provider, info.model));
    md.push_str(&format!("- **Workspace:** `{}`\n", info.cwd));
    md.push_str(&format!("- **Dibuat:** `{}`\n\n---\n\n", info.created_at));

    for m in &msgs {
        match m.role {
            Role::System => continue,
            Role::User => {
                let text: String = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text(t) if !t.trim().is_empty() => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !text.trim().is_empty() {
                    md.push_str("## User\n\n");
                    md.push_str(&crate::security::redact_secrets(text.trim()));
                    md.push_str("\n\n");
                }
            }
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let mut tools_used = Vec::new();
                for b in &m.content {
                    match b {
                        Block::Text(t) if !t.trim().is_empty() => text_parts.push(t.trim()),
                        Block::ToolUse { name, .. } => tools_used.push(name.as_str()),
                        _ => {}
                    }
                }
                if !text_parts.is_empty() || !tools_used.is_empty() {
                    md.push_str("## Selena\n\n");
                    if !tools_used.is_empty() {
                        md.push_str(&format!("_Tools: `{}`_\n\n", tools_used.join("`, `")));
                    }
                    if !text_parts.is_empty() {
                        md.push_str(&crate::security::redact_secrets(&text_parts.join("\n\n")));
                        md.push_str("\n\n");
                    }
                }
            }
            Role::Tool => continue,
        }
    }

    let short_id: String = info
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    let filename = if short_id.is_empty() {
        "selen-session.md".to_string()
    } else {
        format!("selen-{short_id}.md")
    };
    HttpResponse::ok_bytes(
        "text/markdown; charset=utf-8",
        md.into_bytes(),
        "no-store",
    )
    .with_header(
        "Content-Disposition",
        format!("attachment; filename=\"{filename}\""),
    )
}

fn hydrate_session_plan_for_web(
    store: &Store,
    session_id: &str,
    raw_msgs: &[Message],
) -> Vec<crate::tools::plan::PlanStep> {
    let mut steps = crate::agent::hydrate_plan_state_from_messages(raw_msgs);
    if steps.is_empty() {
        if let Ok(Some(cp)) = store.latest_unconsumed_checkpoint(session_id) {
            if let Ok(cp_steps) =
                serde_json::from_str::<Vec<crate::tools::plan::PlanStep>>(&cp.plan_json)
            {
                steps = cp_steps;
            }
        }
    }
    // v0.5.63: bila seluruh tahap pada rencana lama sudah `done` (100% tuntas), jangan
    // tampilkan lagi sebagai todo aktif saat sesi dibuka ulang atau berpindah topik baru.
    if !steps.is_empty() && steps.iter().all(|s| s.status == "done") {
        return Vec::new();
    }
    steps
}

/// Format pesan galat provider/upstream agar mudah dibaca manusia (Minor / Audit S7),
/// tidak menyuguhkan JSON mentah upstream sebagai wajah error di UI.
/// Mengembalikan `(pesan_manusiawi, opsional_detail_mentah)`.
pub fn format_human_provider_error(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("Terjadi galat tak terduga saat memproses permintaan.".into(), None);
    }
    // Jika bukan error HTTP/JSON upstream (mis. "Dibatalkan oleh pengguna."), kembalikan apa adanya.
    let looks_json_or_http = trimmed.contains("{\"error\"")
        || trimmed.contains("\"error\":")
        || trimmed.contains("provider membalas ")
        || trimmed.contains("404 Not Found:")
        || trimmed.contains("429 Too Many Requests:")
        || trimmed.contains("401 Unauthorized:")
        || trimmed.contains("403 Forbidden:")
        || trimmed.contains("500 Internal Server Error:")
        || trimmed.contains("502 Bad Gateway:")
        || trimmed.contains("503 Service Unavailable:");
    if !looks_json_or_http {
        return (trimmed.to_string(), None);
    }

    // Ekstrak kode HTTP bila ada.
    let status_code = ["401", "403", "404", "429", "500", "502", "503", "504"]
        .iter()
        .copied()
        .find(|code| {
            trimmed.contains(&format!(" {code} "))
                || trimmed.starts_with(&format!("{code} "))
                || trimmed.contains(&format!("[{code}]"))
        });

    // Ekstrak pesan paling dalam dari JSON `{"error":{"message":...}}` (termasuk JSON berlapis dari router).
    fn extract_inner_err_msg(s: &str, depth: usize) -> Option<String> {
        if depth > 3 {
            return None;
        }
        let start = s.find('{')?;
        let candidate = &s[start..];
        let parsed: Value = serde_json::from_str(candidate)
            .ok()
            .or_else(|| {
                let end = candidate.rfind('}')?;
                serde_json::from_str(&candidate[..=end]).ok()
            })?;
        let msg = parsed
            .get("error")
            .and_then(|e| e.get("message").or_else(|| e.as_str().map(|_| e)))
            .and_then(|v| v.as_str())
            .or_else(|| parsed.get("message").and_then(|v| v.as_str()))?
            .trim()
            .to_string();
        if msg.is_empty() {
            return None;
        }
        if msg.contains('{') {
            if let Some(deeper) = extract_inner_err_msg(&msg, depth + 1) {
                return Some(deeper);
            }
        }
        Some(msg)
    }

    let inner = extract_inner_err_msg(trimmed, 0);
    let inner_low = inner.as_deref().unwrap_or("").to_ascii_lowercase();
    let human = if inner_low.contains("no active credentials") || inner_low.contains("model_not_found") {
        let detail_part = inner.as_deref().unwrap_or("model/kredensial tidak tersedia");
        format!("Model atau kredensial provider sedang tidak aktif ({detail_part}). Pilih model lain di pemilih model lalu coba lagi.")
    } else if status_code == Some("429")
        || inner_low.contains("rate limit")
        || inner_low.contains("usage limit")
        || inner_low.contains("quota")
    {
        let detail_part = inner.as_deref().unwrap_or("batas pemakaian sementara tercapai");
        format!("Batas pemakaian / rate limit provider tercapai ({detail_part}). Tunggu sebentar atau ganti ke model lain.")
    } else if matches!(status_code, Some("401" | "403")) || inner_low.contains("unauthorized") || inner_low.contains("invalid api key") {
        let detail_part = inner.as_deref().unwrap_or("kunci API ditolak");
        format!("Autentikasi ke provider gagal ({detail_part}). Periksa pengaturan provider atau pilih model lain.")
    } else if matches!(status_code, Some("500" | "502" | "503" | "504")) {
        let code = status_code.unwrap_or("5xx");
        let detail_part = inner.as_deref().unwrap_or("layanan upstream sedang gangguan");
        format!("Layanan provider sedang bermasalah ({code}: {detail_part}). Coba lagi beberapa saat atau pilih model lain.")
    } else if status_code == Some("404") {
        let detail_part = inner.as_deref().unwrap_or("model atau endpoint tidak ditemukan");
        format!("Model tidak ditemukan di provider ({detail_part}). Pilih model lain lalu coba lagi.")
    } else if let Some(msg) = inner {
        format!("Permintaan ke provider gagal: {msg}")
    } else {
        "Permintaan ke provider model gagal. Silakan coba lagi atau ganti model.".to_string()
    };

    (human, Some(trimmed.to_string()))
}

fn handle_session_detail(session_id: &str, state: &SharedState) -> HttpResponse {
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::not_found();
    };
    let raw_msgs = state.store.load_messages(&info.id).unwrap_or_default();
    let (mut messages, assistant_raw_ends, all_tool_events) =
        project_messages_for_web_full(&raw_msgs, &info.created_at, &info.cwd);
    let plan_steps: Vec<Value> = hydrate_session_plan_for_web(&state.store, &info.id, &raw_msgs)
        .into_iter()
        .map(|s| json!({ "text": s.text, "status": s.status }))
        .collect();

    // Tempelkan setiap catatan `💾 Selena improvement:` tepat di bawah pesan asisten pemicunya
    // (berdasarkan `covered_msg_count`), bukan mengambang/menempel permanen di level sesi.
    if let Ok(rows) = state.store.list_session_improvements_with_coverage(&info.id) {
        for (idx, (rid, report, ts, covered_cnt)) in rows.into_iter().enumerate() {
            let clean = report
                .trim()
                .strip_prefix("💾 Selena improvement:")
                .map(str::trim)
                .unwrap_or_else(|| report.trim())
                .to_string();
            let item = json!({
                "id": format!("imp-review-{rid}-{idx}"),
                "timestamp": ts,
                "text": clean,
                "rawLine": format!("💾 Selena improvement: {clean}")
            });
            // Cari pesan asisten terakhir yang berada pada atau sebelum `covered_cnt` (atau terakhir bila terkompaksi).
            let target_msg_idx = if covered_cnt > 0 {
                assistant_raw_ends
                    .iter()
                    .rev()
                    .find(|&&(_, raw_end)| raw_end < covered_cnt)
                    .or_else(|| assistant_raw_ends.last())
                    .map(|&(msg_idx, _)| msg_idx)
            } else {
                assistant_raw_ends.last().map(|&(msg_idx, _)| msg_idx)
            };
            if let Some(mi) = target_msg_idx {
                if let Some(obj) = messages.get_mut(mi).and_then(|v| v.as_object_mut()) {
                    let arr = obj
                        .entry("improvements".to_string())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(list) = arr.as_array_mut() {
                        list.push(item);
                    }
                }
            }
        }
    }
    let run_changes_list = state
        .store
        .list_session_run_changes(&info.id)
        .unwrap_or_default();
    let in_allowed = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces).is_ok();
    HttpResponse::ok_json(&json!({
        "session": {
            "id": info.id,
            "title": info.title,
            "cwd": info.cwd,
            "provider": info.provider,
            "model": info.model,
            "createdAt": info.created_at,
            "updatedAt": info.created_at,
            "messageCount": messages.len(),
            "source": "sqlite",
            "inSandbox": in_allowed,
            "resumable": in_allowed,
            "messages": messages,
            "plan": plan_steps,
            "toolEvents": all_tool_events,
            "improvements": [],
            "runChanges": run_changes_list
        }
    }))
}

/// `GET /api/sessions/:id/changes` — daftar seluruh run perubahan berkas pada satu sesi (`v0.5.77`).
fn handle_session_run_changes(session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.trim().is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "sessionId wajib diisi" }),
        );
    }
    match state.store.list_session_run_changes(session_id) {
        Ok(runs) => HttpResponse::ok_json(&json!({ "ok": true, "runs": runs })),
        Err(e) => HttpResponse::json_status(500, "Internal Server Error", &json!({ "error": e.to_string() })),
    }
}

/// `GET /api/runs/:runId/changes` — ringkasan perubahan berkas (+N -M & daftar berkas) untuk 1 run (`v0.5.77`).
fn handle_run_changes(run_id: &str, state: &SharedState) -> HttpResponse {
    if run_id.trim().is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "runId wajib diisi" }),
        );
    }
    match state.store.get_run_change_summary(run_id) {
        Ok(Some(changes)) => HttpResponse::ok_json(&json!({ "ok": true, "changes": changes })),
        Ok(None) => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({ "error": "Catatan perubahan berkas untuk run ini tidak ditemukan" }),
        ),
        Err(e) => HttpResponse::json_status(500, "Internal Server Error", &json!({ "error": e.to_string() })),
    }
}

/// `GET /api/runs/:runId/diff?path=<relPath>` — unified diff satu berkas dalam run (`v0.5.77`).
fn handle_run_file_diff(req: &HttpRequest, run_id: &str, state: &SharedState) -> HttpResponse {
    if run_id.trim().is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "runId wajib diisi" }),
        );
    }
    let Some(rel_path) = req
        .query
        .get("path")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "parameter query 'path' wajib diisi" }),
        );
    };
    if rel_path.contains("..") {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({ "error": "path traversal ditolak" }),
        );
    }
    match state.store.get_run_file_diff(run_id, rel_path) {
        Ok(Some(diff)) => HttpResponse::ok_json(&json!({ "ok": true, "diff": diff })),
        Ok(None) => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({ "error": format!("Diff untuk berkas '{rel_path}' pada run ini tidak ditemukan") }),
        ),
        Err(e) => HttpResponse::json_status(500, "Internal Server Error", &json!({ "error": e.to_string() })),
    }
}

/// `POST /api/sessions/:id/restore` — pulihkan run perubahan terbaru yang belum dipulihkan pada sesi (`v0.5.83`).
fn handle_session_restore(session_id: &str, state: &SharedState) -> HttpResponse {
    if session_id.trim().is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "sessionId wajib diisi" }),
        );
    }
    match state.store.latest_unrestored_run_changes(session_id) {
        Ok(Some(latest)) => handle_run_restore(&latest.run_id, state),
        Ok(None) => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({ "error": "Tidak ada run perubahan belum dipulihkan pada sesi ini" }),
        ),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({ "error": e.to_string() }),
        ),
    }
}

/// `POST /api/runs/:runId/restore` — pulihkan seluruh berkas pada run ke snapshot sebelum run (`v0.5.77`).
fn handle_run_restore(run_id: &str, state: &SharedState) -> HttpResponse {
    if run_id.trim().is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({ "error": "runId wajib diisi" }),
        );
    }
    let summary = match state.store.get_run_change_summary(run_id) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return HttpResponse::json_status(
                404,
                "Not Found",
                &json!({ "error": "Catatan perubahan untuk run ini tidak ditemukan" }),
            );
        }
        Err(e) => {
            return HttpResponse::json_status(
                500,
                "Internal Server Error",
                &json!({ "error": e.to_string() }),
            );
        }
    };
    let allowed_root = match resolve_allowed_workspace(&summary.cwd, &state.allowed_workspaces) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::json_status(
                403,
                "Forbidden",
                &json!({ "error": msg, "code": "WORKSPACE_NOT_ALLOWED" }),
            );
        }
    };
    match state.store.restore_run_changes(run_id, Some(&allowed_root)) {
        Ok(report) => {
            let updated = state.store.get_run_change_summary(run_id).ok().flatten();
            HttpResponse::ok_json(&json!({
                "ok": true,
                "report": report,
                "changes": updated
            }))
        }
        Err(e) => HttpResponse::json_status(
            409,
            "Conflict",
            &json!({ "error": e.to_string() }),
        ),
    }
}

fn summarize_tool_args_brief(args: &Value) -> String {
    for key in ["path", "command", "cmd", "query", "pattern", "url", "name", "action"] {
        if let Some(s) = args.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let cut: String = s.chars().take(120).collect();
            return cut;
        }
    }
    let raw = args.to_string();
    if raw == "{}" || raw == "null" {
        String::new()
    } else {
        raw.chars().take(120).collect()
    }
}

fn summarize_tool_result_brief(content: &str) -> String {
    let first = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    first.chars().take(140).collect()
}

fn project_messages_for_web_full(
    raw: &[Message],
    fallback_ts: &str,
    session_cwd: &str,
) -> (Vec<Value>, Vec<(usize, usize)>, Vec<Value>) {
    let mut out = Vec::new();
    let mut assistant_raw_ends: Vec<(usize, usize)> = Vec::new();
    let mut all_tool_events: Vec<Value> = Vec::new();
    let mut pending_files: Vec<Value> = Vec::new();
    let mut pending_tools: Vec<Value> = Vec::new();
    let mut tool_idx_by_call_id: HashMap<String, usize> = HashMap::new();
    let cwd_path = PathBuf::from(session_cwd);
    let data_root = selen_data_root();
    let mut file_seq = 0usize;
    let mut tool_seq = 0usize;

    for (idx, m) in raw.iter().enumerate() {
        // v0.5.71: saring pesan nudge kelanjutan sintetis agar TIDAK pernah tampil sebagai pesan user di Web UI.
        if m.role == Role::User
            && crate::agent::truncation::is_synthetic_continuation_nudge(&m.plain_text())
        {
            continue;
        }
        if m.role == Role::User {
            // Reset akumulasi berkas/tool per giliran user sejati (non-tool-result).
            let has_user_text = m
                .content
                .iter()
                .any(|b| matches!(b, Block::Text(t) if !t.trim().is_empty()));
            if has_user_text {
                pending_tools.clear();
                tool_idx_by_call_id.clear();
            }
        }

        // Cocokkan hasil `Block::ToolResult` pada pesan Role::Tool atau Role::User ke trace tool giliran ini (B1 riwayat).
        for b in &m.content {
            if let Block::ToolResult {
                id,
                content,
                is_error,
            } = b
            {
                let res_summary = summarize_tool_result_brief(content);
                let res_detail: String = content.chars().take(1200).collect();
                let final_status = if *is_error { "error" } else { "ok" };
                if let Some(&pos) = tool_idx_by_call_id.get(id) {
                    if let Some(ev) = pending_tools.get_mut(pos) {
                        ev["status"] = json!(final_status);
                        if !res_summary.is_empty() {
                            let prev_sum = ev["summary"].as_str().unwrap_or("").to_string();
                            if prev_sum.is_empty() {
                                ev["summary"] = json!(res_summary);
                            } else {
                                ev["detail"] = json!(format!("Args: {prev_sum}\n\n{res_detail}"));
                            }
                        } else if !res_detail.is_empty() {
                            ev["detail"] = json!(res_detail);
                        }
                    }
                }
            }
        }

        // Kumpulkan berkas `send_file` & panggilan tool (`Block::ToolUse`) pada pesan Assistant (B1 riwayat).
        if m.role == Role::Assistant {
            for b in &m.content {
                if let Block::ToolUse { id, name, args } = b {
                    tool_seq += 1;
                    let arg_sum = summarize_tool_args_brief(args);
                    let pos = pending_tools.len();
                    pending_tools.push(json!({
                        "id": format!("hist-te-{idx}-{tool_seq}"),
                        "timestamp": fallback_ts,
                        "kind": "tool",
                        "name": name,
                        "summary": arg_sum,
                        "status": "ok"
                    }));
                    tool_idx_by_call_id.insert(id.clone(), pos);

                    if name == "send_file" {
                        if let Some(raw_p) = args.get("path").and_then(|v| v.as_str()) {
                            let caption = args
                                .get("caption")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            if let Ok((canon, size_bytes, is_image)) =
                                validate_send_file_target_in_workspaces(
                                    raw_p,
                                    &cwd_path,
                                    &[],
                                    data_root.as_deref(),
                                    TELEGRAM_MAX_FILE_BYTES,
                                )
                            {
                                file_seq += 1;
                                let fname = canon
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("berkas")
                                    .to_string();
                                let mime = guess_download_mime(&canon).to_string();
                                let dl_url = format!(
                                    "/api/files/download?path={}&cwd={}",
                                    percent_encode_simple(raw_p),
                                    percent_encode_simple(session_cwd)
                                );
                                pending_files.push(json!({
                                    "id": format!("hist-file-{idx}-{file_seq}"),
                                    "name": fname,
                                    "sizeBytes": size_bytes,
                                    "mimeType": mime,
                                    "isImage": is_image,
                                    "downloadUrl": dl_url,
                                    "caption": caption
                                }));
                            }
                        }
                    }
                }
            }
        }

        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            _ => continue,
        };
        let text: String = m
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text(t) if !t.trim().is_empty() => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            continue;
        }
        let mut msg_obj = json!({
            "id": format!("m-{idx}"),
            "role": role,
            "content": text,
            "timestamp": fallback_ts
        });
        if role == "assistant" {
            if !pending_files.is_empty() {
                msg_obj["files"] = Value::Array(std::mem::take(&mut pending_files));
            }
            if !pending_tools.is_empty() {
                let tools_for_msg = std::mem::take(&mut pending_tools);
                all_tool_events.extend(tools_for_msg.iter().cloned());
                msg_obj["toolEvents"] = Value::Array(tools_for_msg);
                tool_idx_by_call_id.clear();
            }
            assistant_raw_ends.push((out.len(), idx));
        }
        out.push(msg_obj);
    }
    if !pending_tools.is_empty() {
        all_tool_events.extend(pending_tools);
    }
    (out, assistant_raw_ends, all_tool_events)
}

#[allow(dead_code)]
fn project_messages_for_web(raw: &[Message], fallback_ts: &str, session_cwd: &str) -> Vec<Value> {
    project_messages_for_web_full(raw, fallback_ts, session_cwd).0
}

fn sanitize_content_disposition_filename(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_graphic() && !matches!(*c, '"' | '\\' | '/' | ';'))
        .take(120)
        .collect();
    if clean.is_empty() {
        "download.bin".to_string()
    } else {
        clean
    }
}

fn handle_file_download(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let inline = matches!(
        req.query.get("inline").map(String::as_str),
        Some("1" | "true")
    );
    let target: Option<(PathBuf, String, String)> =
        if let Some(id) = req.query.get("id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            state
                .downloads
                .lock()
                .ok()
                .and_then(|m| m.get(id).cloned())
                .map(|r| (r.path, r.name, r.mime_type))
        } else if let Some(raw_path) = req
            .query
            .get("path")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let cwd = match req
                .query
                .get("cwd")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                Some(raw_ws) => match resolve_allowed_workspace(raw_ws, &state.allowed_workspaces) {
                    Ok(p) => p,
                    Err(msg) => {
                        return HttpResponse::json_status(
                            403,
                            "Forbidden",
                            &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
                        );
                    }
                },
                None => normalize_sandbox_path(&state.cfg.default_workspace),
            };
            let extras: Vec<PathBuf> = state
                .allowed_workspaces
                .iter()
                .map(|w| PathBuf::from(&w.path))
                .collect();
            let data_root = selen_data_root();
            match validate_send_file_target_in_workspaces(
                raw_path,
                &cwd,
                &extras,
                data_root.as_deref(),
                TELEGRAM_MAX_FILE_BYTES,
            ) {
                Ok((canon, _, _)) => {
                    let fname = canon
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("berkas")
                        .to_string();
                    let mime = guess_download_mime(&canon).to_string();
                    Some((canon, fname, mime))
                }
                Err(e) => {
                    return HttpResponse::json_status(
                        403,
                        "Forbidden",
                        &json!({"error": e.to_string()}),
                    );
                }
            }
        } else {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Parameter 'id' atau 'path' wajib diisi."}),
            );
        };

    let Some((path, name, mime)) = target else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Berkas unduhan tidak ditemukan atau sudah kedaluwarsa."}),
        );
    };
    if is_secret_file(&path) {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": "Berkas rahasia dilarang diunduh."}),
        );
    }
    let Ok(meta) = std::fs::metadata(&path) else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Berkas tidak ditemukan di disk."}),
        );
    };
    if !meta.is_file() || meta.len() > TELEGRAM_MAX_FILE_BYTES {
        return HttpResponse::json_status(
            403,
            "Forbidden",
            &json!({"error": "Berkas bukan file biasa atau melebihi batas 50 MB."}),
        );
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": "Gagal membaca berkas untuk diunduh."}),
        );
    };
    let safe_name = sanitize_content_disposition_filename(&name);
    let disp = if inline && mime.starts_with("image/") {
        format!("inline; filename=\"{safe_name}\"")
    } else {
        format!("attachment; filename=\"{safe_name}\"")
    };
    HttpResponse::ok_bytes(&mime, bytes, "private, no-store")
        .with_header("Content-Disposition", disp)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    content_base64: Option<String>,
    #[serde(default)]
    content_text: Option<String>,
}

fn handle_post_upload(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let body: UploadBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON unggahan tidak valid."}),
            );
        }
    };
    let cwd = match body.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match resolve_allowed_workspace(raw, &state.allowed_workspaces) {
            Ok(p) => p,
            Err(msg) => {
                return HttpResponse::json_status(
                    403,
                    "Forbidden",
                    &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
                );
            }
        },
        None => normalize_sandbox_path(&state.cfg.default_workspace),
    };

    let bytes = if let Some(b64) = body.content_base64.as_deref() {
        match decode_base64_std(b64) {
            Ok(b) => b,
            Err(e) => {
                let msg = e.to_string();
                let status = if msg.contains("melebihi batas") {
                    413
                } else {
                    400
                };
                let reason = if status == 413 {
                    "Payload Too Large"
                } else {
                    "Bad Request"
                };
                return HttpResponse::json_status(status, reason, &json!({"error": msg}));
            }
        }
    } else if let Some(txt) = body.content_text.as_deref() {
        txt.as_bytes().to_vec()
    } else {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Isi berkas kosong (wajib contentBase64 atau contentText)."}),
        );
    };

    if bytes.len() > WEB_UPLOAD_MAX_BYTES {
        let mb = (bytes.len() as f64) / (1024.0 * 1024.0);
        return HttpResponse::json_status(
            413,
            "Payload Too Large",
            &json!({
                "error": format!(
                    "Berkas ({mb:.1} MB) melebihi batas unggahan Web UI {} MB.",
                    WEB_UPLOAD_MAX_BYTES / (1024 * 1024)
                )
            }),
        );
    }

    match save_web_upload_bytes(
        &cwd,
        body.file_name.as_deref(),
        body.mime_type.as_deref(),
        &bytes,
    ) {
        Ok(saved) => HttpResponse::ok_json(&json!({
            "ok": true,
            "file": saved
        })),
        Err(e) => HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": format!("Gagal menyimpan berkas: {e}")}),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatStreamBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    plan_mode: bool,
    #[serde(default)]
    approval_mode: Option<String>,
    #[serde(default, alias = "auto_approve")]
    auto_approve: Option<bool>,
    #[serde(default)]
    attachments: Vec<WebAttachmentRef>,
}

async fn handle_chat_stream(
    req: HttpRequest,
    stream: &mut tokio::net::TcpStream,
    state: Arc<SharedState>,
) {
    let body: ChatStreamBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            let _ = HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON chat tidak valid."}),
            )
            .write_to(stream)
            .await;
            return;
        }
    };
    let text = body
        .message
        .or(body.prompt)
        .unwrap_or_default()
        .trim()
        .to_string();
    if text.is_empty() && body.attachments.is_empty() {
        let _ = HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Pesan tidak boleh kosong."}),
        )
        .write_to(stream)
        .await;
        return;
    }
    let cwd = match body.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match resolve_allowed_workspace(raw, &state.allowed_workspaces) {
            Ok(p) => p,
            Err(msg) => {
                let _ = HttpResponse::json_status(
                    403,
                    "Forbidden",
                    &json!({"error": msg, "code": "WORKSPACE_NOT_ALLOWED"}),
                )
                .write_to(stream)
                .await;
                return;
            }
        },
        None => normalize_sandbox_path(&state.cfg.default_workspace),
    };

    for att in &body.attachments {
        if let Err(e) = validate_web_upload_rel_path(&cwd, &att.rel_path) {
            let _ = HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": e.to_string()}),
            )
            .write_to(stream)
            .await;
            return;
        }
    }
    let clean_sid = body
        .session_id
        .filter(|s| !s.trim().is_empty() && !s.starts_with("draft-"));

    // v0.5.83 (Cacat 1): cegat perintah garis-miring harness pada `/api/chat/stream` juga,
    // sehingga `/undo` maupun perintah tak dikenal seperti `/ngawur` yang dikirim langsung ke
    // endpoint chat stream TIDAK PERNAH bocor ke model LLM.
    let mut effective_prompt = format_web_attachments_prompt(&body.attachments, &text);
    if body.attachments.is_empty()
        && text.starts_with('/')
        && !matches!(
            crate::repl::parse_slash_command(&text),
            crate::repl::SlashCommand::NotCommand
        )
    {
        if let Some(exp) = crate::custom_commands::expand_custom_command(&cwd, &text) {
            effective_prompt = exp.prompt;
        } else {
            let cmd_body = WebCommandBody {
                command: text.clone(),
                session_id: clean_sid.clone(),
                cwd: Some(cwd.to_string_lossy().to_string()),
                cache_rem_secs: None,
            };
            let cmd_resp = execute_web_command_body(&cmd_body, &state);
            let parsed: Value = serde_json::from_slice(&cmd_resp.body).unwrap_or_else(|_| {
                json!({
                    "ok": false,
                    "reply": "Perintah harness ditolak."
                })
            });
            let cmd_ok = parsed.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let reply_text = parsed
                .get("reply")
                .or_else(|| parsed.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("Perintah garis-miring tidak dikenal oleh harness (tidak diteruskan ke model).")
                .to_string();
            let run_id = format!("cmd-{}", uuid::Uuid::new_v4().simple());
            let sid_str = clean_sid.clone().unwrap_or_default();
            let run_changes_opt = if !sid_str.is_empty() {
                state
                    .store
                    .latest_session_run_changes(&sid_str)
                    .ok()
                    .flatten()
            } else {
                None
            };
            let Ok(mut sse) = SseWriter::start(stream).await else {
                return;
            };
            let _ = sse
                .send_event(
                    "run_start",
                    &json!({
                        "type": "run_start",
                        "runId": run_id,
                        "sessionId": sid_str,
                        "dbSessionId": sid_str,
                        "commandPreview": text,
                        "cwd": cwd.to_string_lossy().to_string(),
                        "harnessCommand": true,
                        "source": "selen"
                    }),
                )
                .await;
            let asst_msg = json!({
                "id": format!("asst-cmd-{}", uuid::Uuid::new_v4().simple()),
                "role": "assistant",
                "content": reply_text,
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "model": "harness",
                "provider": "harness",
                "status": if cmd_ok { "ok" } else { "error" },
                "harnessCommand": true,
                "durationMs": 0,
                "exitCode": if cmd_ok { 0 } else { 1 },
                "runChanges": run_changes_opt
            });
            let _ = sse
                .send_event(
                    "done",
                    &json!({
                        "type": "done",
                        "runId": run_id,
                        "sessionId": sid_str,
                        "dbSessionId": sid_str,
                        "text": reply_text,
                        "assistantMessage": asst_msg,
                        "harnessCommand": true,
                        "ok": cmd_ok,
                        "runChanges": run_changes_opt,
                        "exitCode": if cmd_ok { 0 } else { 1 },
                        "durationMs": 0
                    }),
                )
                .await;
            let _ = sse.finish().await;
            return;
        }
    }

    let run_id = format!("run-{}", uuid::Uuid::new_v4().simple());
    let approval_mode_str = if body
        .approval_mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("auto"))
        .unwrap_or(false)
        || body.auto_approve == Some(true)
    {
        "auto"
    } else {
        "interactive"
    };
    let auto_approve = approval_mode_str == "auto";
    let started = Instant::now();
    let started_at = chrono::Utc::now().to_rfc3339();
    let (cfg_prov, cfg_model) = effective_active_provider_model(&state);
    let eff_model = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(cfg_model);
    let eff_provider = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(cfg_prov);
    let prompt_preview: String = text.chars().take(240).collect();

    let (ev_tx, mut ev_rx) = mpsc::channel::<WebStreamEvent>(128);
    let (app_tx, mut app_rx) = mpsc::channel::<ApprovalRequest>(16);
    let (ask_tx, mut ask_rx) = mpsc::channel::<crate::tools::ask::AskUserRequest>(8);
    let (steer_tx, steer_rx) = mpsc::unbounded_channel::<String>();

    let chat_req = WebChatRequest {
        run_id: run_id.clone(),
        message: effective_prompt,
        session_id: clean_sid.clone(),
        cwd: cwd.clone(),
        provider: body.provider.clone(),
        model: body.model.clone(),
        reasoning_effort: body.reasoning_effort.clone(),
        plan_mode: body.plan_mode,
        auto_approve,
        steer_rx: Some(Arc::new(tokio::sync::Mutex::new(steer_rx))),
        ask_tx: Some(ask_tx),
    };

    let initial_db_msg_count = clean_sid
        .as_deref()
        .and_then(|sid| state.store.load_messages(sid).ok())
        .map(|m| m.len())
        .unwrap_or(0);

    let exec = Arc::clone(&state.executor);
    let join = tokio::spawn(async move {
        exec.run_chat(chat_req, ev_tx, app_tx).await;
    });
    let abort_exec = join.abort_handle();
    let approve_all_flag = Arc::new(AtomicBool::new(auto_approve));
    let approval_policy = Arc::new(Mutex::new(crate::security::ApprovalPolicy::new(
        if auto_approve {
            crate::security::ApprovalMode::AutoAll
        } else {
            crate::security::ApprovalMode::Ask
        },
    )));
    let (resolved_tx, mut resolved_rx) = mpsc::unbounded_channel::<(String, String)>();
    let (ask_resolved_tx, mut ask_resolved_rx) = mpsc::unbounded_channel::<(String, String)>();
    let (tx, rx) = broadcast::channel::<BroadcastFrame>(2048);

    let run = Arc::new(ActiveRun {
        run_id: run_id.clone(),
        cwd: cwd.to_string_lossy().to_string(),
        provider: eff_provider.clone(),
        model: eff_model.clone(),
        plan_mode: body.plan_mode,
        approval_mode: approval_mode_str.to_string(),
        prompt_preview,
        started_at,
        started_instant: started,
        abort_exec,
        abort_coord: Mutex::new(None),
        approve_all: Arc::clone(&approve_all_flag),
        approval_policy: Arc::clone(&approval_policy),
        resolved_tx,
        ask_resolved_tx,
        steer_tx,
        tx,
        snap: Mutex::new(RunSnapshot {
            seq: 0,
            session_id: clean_sid.clone(),
            initial_db_msg_count,
            text: String::new(),
            reasoning: String::new(),
            plan_steps: Vec::new(),
            tool_events: Vec::new(),
            improvements: Vec::new(),
            files: Vec::new(),
            written_files: Vec::new(),
            actual_model: None,
            approvals: Vec::new(),
            asks: Vec::new(),
            finished: false,
            done_frame: None,
        }),
    });

    if let Ok(mut runs) = state.runs.lock() {
        // Bersihkan run selesai lama bila melebihi 20 entri agar memori tetap hemat.
        if runs.len() >= 20 {
            let stale: Vec<String> = runs
                .iter()
                .filter(|(_, r)| r.snap.lock().map(|s| s.finished).unwrap_or(false))
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                runs.remove(&k);
            }
        }
        runs.insert(run_id.clone(), Arc::clone(&run));
    }

    // Coordinator terpisah dari soket HTTP: refresh / putus koneksi klien TIDAK
    // membatalkan pekerjaan Selena maupun permintaan approval yang sedang menunggu.
    let coord_run = Arc::clone(&run);
    let coord_state = Arc::clone(&state);
    let coord_clean_sid = clean_sid.clone();
    let coord_handle = tokio::spawn(async move {
        let mut ev_closed = false;
        let mut app_closed = false;
        let mut ask_closed = false;
        let mut tool_seq = 0usize;
        let mut emitted_terminal = false;

        while !(ev_closed && app_closed && ask_closed) {
            tokio::select! {
                ev = ev_rx.recv(), if !ev_closed => {
                    match ev {
                        Some(WebStreamEvent::Start { run_id: rid, session_id }) => {
                            let payload = json!({
                                "type": "run_start",
                                "runId": rid,
                                "sessionId": session_id,
                                "dbSessionId": session_id,
                                "commandPreview": "selen web (native)",
                                "cwd": coord_run.cwd,
                                "approvalMode": coord_run.approval_mode,
                                "resumedSessionId": coord_clean_sid,
                                "source": "selen"
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                if !session_id.is_empty() {
                                    s.session_id = Some(session_id);
                                }
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "run_start".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::Delta { text }) => {
                            let payload = json!({
                                "type": "delta",
                                "runId": coord_run.run_id,
                                "text": text
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                if s.text.len() < 262_144 {
                                    s.text.push_str(&text);
                                }
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "delta".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::Reasoning { text }) => {
                            let payload = json!({
                                "type": "reasoning",
                                "runId": coord_run.run_id,
                                "text": text
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                if s.reasoning.len() < 65_536 {
                                    s.reasoning.push_str(&text);
                                }
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "reasoning".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::Plan { steps }) => {
                            let done_cnt = steps.iter().filter(|s| s.status == "done").count();
                            let total_cnt = steps.len();
                            let step_vals: Vec<Value> = steps
                                .iter()
                                .map(|s| json!({ "text": s.text, "status": s.status }))
                                .collect();
                            let payload = json!({
                                "type": "plan",
                                "runId": coord_run.run_id,
                                "steps": step_vals,
                                "done": done_cnt,
                                "total": total_cnt
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.plan_steps = step_vals;
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "plan".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::ToolEvent { name, status, summary }) => {
                            let norm_status = match status.as_str() {
                                "running" => "running",
                                "error" => "error",
                                _ => "ok",
                            };
                            let ts_now = chrono::Utc::now().to_rfc3339();
                            // B1: ketika event akhir (`ok`/`error`) tiba untuk tool yang sedang `running`,
                            // pakai ulang `id` entri `running` yang cocok dan perbarui IN-PLACE di snapshot
                            // agar tidak pernah ada entri "Berjalan" yatim tersisa di Trace.
                            let (ev_obj, seq) = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                let mut applied_file_hint: Option<String> = None;
                                let ev = if norm_status != "running" {
                                    if let Some(open_ev) = s.tool_events.iter_mut().find(|e| {
                                        e.get("status").and_then(|v| v.as_str()) == Some("running")
                                            && e.get("name").and_then(|v| v.as_str()) == Some(name.as_str())
                                    }) {
                                        let prev_summary = open_ev
                                            .get("summary")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        applied_file_hint = Some(prev_summary.clone());
                                        open_ev["status"] = json!(norm_status);
                                        open_ev["timestamp"] = json!(ts_now);
                                        if !summary.is_empty() {
                                            if !prev_summary.is_empty() && prev_summary != summary {
                                                open_ev["detail"] = json!(format!("Args: {prev_summary}\nHasil: {summary}"));
                                            }
                                            open_ev["summary"] = json!(summary);
                                        }
                                        open_ev.clone()
                                    } else {
                                        tool_seq += 1;
                                        let fresh = json!({
                                            "id": format!("te-{tool_seq}"),
                                            "timestamp": ts_now,
                                            "kind": "tool",
                                            "name": name,
                                            "summary": summary,
                                            "status": norm_status
                                        });
                                        if s.tool_events.len() >= 300 {
                                            s.tool_events.remove(0);
                                        }
                                        s.tool_events.push(fresh.clone());
                                        fresh
                                    }
                                } else {
                                    tool_seq += 1;
                                    let fresh = json!({
                                        "id": format!("te-{tool_seq}"),
                                        "timestamp": ts_now,
                                        "kind": "tool",
                                        "name": name,
                                        "summary": summary,
                                        "status": "running"
                                    });
                                    if s.tool_events.len() >= 300 {
                                        s.tool_events.remove(0);
                                    }
                                    s.tool_events.push(fresh.clone());
                                    fresh
                                };
                                // Bagian 2.1 (v0.5.71): catat setiap berkas yang benar-benar diterapkan
                                // lewat `write_file` / `edit_file` / `lsp_rename` agar `fileCount` di
                                // `/api/runs/active` akurat (tidak selalu 0!).
                                if norm_status == "ok"
                                    && matches!(name.as_str(), "write_file" | "edit_file" | "lsp_rename")
                                    && !summary.trim_start().starts_with("Ditolak user")
                                {
                                    let key = extract_written_file_key(
                                        applied_file_hint.as_deref().unwrap_or(""),
                                        &summary,
                                    )
                                    .unwrap_or_else(|| format!("{name}#{}", s.written_files.len() + 1));
                                    if !s.written_files.iter().any(|p| p == &key) {
                                        s.written_files.push(key);
                                    }
                                }
                                (ev, s.seq)
                            } else {
                                tool_seq += 1;
                                (
                                    json!({
                                        "id": format!("te-{tool_seq}"),
                                        "timestamp": ts_now,
                                        "kind": "tool",
                                        "name": name,
                                        "summary": summary,
                                        "status": norm_status
                                    }),
                                    0,
                                )
                            };
                            let payload = json!({
                                "type": "tool_event",
                                "runId": coord_run.run_id,
                                "event": ev_obj
                            });
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "tool_event".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::Improvement { id, text, raw_line }) => {
                            let item = json!({
                                "id": id,
                                "timestamp": chrono::Utc::now().to_rfc3339(),
                                "text": text,
                                "rawLine": raw_line
                            });
                            let payload = json!({
                                "type": "improvement",
                                "runId": coord_run.run_id,
                                "item": item
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.improvements.push(item);
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "improvement".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::FileReady { file }) => {
                            if let Ok(mut reg) = coord_state.downloads.lock() {
                                reg.insert(
                                    file.id.clone(),
                                    RegisteredDownload {
                                        path: file.canonical_path.clone(),
                                        name: file.name.clone(),
                                        mime_type: file.mime_type.clone(),
                                    },
                                );
                            }
                            let file_val = serde_json::to_value(&file).unwrap_or_else(|_| json!({}));
                            let payload = json!({
                                "type": "file_ready",
                                "runId": coord_run.run_id,
                                "file": file_val
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.files.push(file_val);
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "file_ready".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::Done { session_id, final_text }) => {
                            let dur = coord_run.started_instant.elapsed().as_millis() as u64;
                            // B1: pastikan TIDAK ada satu pun entri `tool_events` yang tersisa berstatus `running` saat giliran tuntas.
                            let mut closed_frames: Vec<BroadcastFrame> = Vec::new();
                            let (tool_events_acc, improvements_acc, files_acc, actual_model_opt) =
                                if let Ok(mut s) = coord_run.snap.lock() {
                                    let snap = &mut *s;
                                    for ev in snap.tool_events.iter_mut() {
                                        if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                                            ev["status"] = json!("ok");
                                            snap.seq += 1;
                                            closed_frames.push(BroadcastFrame {
                                                seq: snap.seq,
                                                event: "tool_event".into(),
                                                payload: json!({
                                                    "type": "tool_event",
                                                    "runId": coord_run.run_id,
                                                    "event": ev.clone()
                                                }),
                                                terminal: false,
                                            });
                                        }
                                    }
                                    (
                                        snap.tool_events.clone(),
                                        snap.improvements.clone(),
                                        snap.files.clone(),
                                        snap.actual_model.clone(),
                                    )
                                } else {
                                    (Vec::new(), Vec::new(), Vec::new(), None)
                                };
                            for cf in closed_frames {
                                let _ = coord_run.tx.send(cf);
                            }
                            let run_changes_opt = state
                                .store
                                .get_run_change_summary(&coord_run.run_id)
                                .ok()
                                .flatten();
                            let served_model = actual_model_opt.unwrap_or_else(|| coord_run.model.clone());
                            let asst_msg = json!({
                                "id": format!("asst-{}", uuid::Uuid::new_v4().simple()),
                                "role": "assistant",
                                "content": final_text,
                                "timestamp": chrono::Utc::now().to_rfc3339(),
                                "model": served_model,
                                "provider": coord_run.provider,
                                "planMode": coord_run.plan_mode,
                                "status": "ok",
                                "durationMs": dur,
                                "exitCode": 0,
                                "toolEvents": tool_events_acc,
                                "improvements": improvements_acc,
                                "files": files_acc,
                                "runChanges": run_changes_opt
                            });
                            let payload = json!({
                                "type": "done",
                                "runId": coord_run.run_id,
                                "sessionId": session_id,
                                "dbSessionId": session_id,
                                "text": final_text,
                                "assistantMessage": asst_msg,
                                "runChanges": run_changes_opt,
                                "exitCode": 0,
                                "durationMs": dur,
                                "cacheTtlSecs": crate::agent::context::PROMPT_CACHE_TTL_SECS,
                                "lastCacheTouchAt": chrono::Utc::now().to_rfc3339()
                            });
                            let frame = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                if !session_id.is_empty() {
                                    s.session_id = Some(session_id);
                                }
                                s.finished = true;
                                s.approvals.clear();
                s.asks.clear();
                                let f = BroadcastFrame {
                                    seq: s.seq,
                                    event: "done".into(),
                                    payload,
                                    terminal: true,
                                };
                                s.done_frame = Some(f.clone());
                                f
                            } else {
                                BroadcastFrame {
                                    seq: 0,
                                    event: "done".into(),
                                    payload,
                                    terminal: true,
                                }
                            };
                            let _ = coord_run.tx.send(frame);
                            emitted_terminal = true;
                            break;
                        }
                        Some(WebStreamEvent::Error { message }) => {
                            let (human_msg, raw_detail) = format_human_provider_error(&message);
                            let dur = coord_run.started_instant.elapsed().as_millis() as u64;
                            let mut closed_frames: Vec<BroadcastFrame> = Vec::new();
                            let (sid_opt, partial_text, reasoning, closed_tools, files_acc, improvements_acc) =
                                if let Ok(mut s) = coord_run.snap.lock() {
                                    let snap = &mut *s;
                                    for ev in snap.tool_events.iter_mut() {
                                        if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                                            ev["status"] = json!("error");
                                            snap.seq += 1;
                                            closed_frames.push(BroadcastFrame {
                                                seq: snap.seq,
                                                event: "tool_event".into(),
                                                payload: json!({
                                                    "type": "tool_event",
                                                    "runId": coord_run.run_id,
                                                    "event": ev.clone()
                                                }),
                                                terminal: false,
                                            });
                                        }
                                    }
                                    (
                                        snap.session_id.clone(),
                                        snap.text.clone(),
                                        snap.reasoning.clone(),
                                        snap.tool_events.clone(),
                                        snap.files.clone(),
                                        snap.improvements.clone(),
                                    )
                                } else {
                                    (None, String::new(), String::new(), Vec::new(), Vec::new(), Vec::new())
                                };
                            for cf in closed_frames {
                                let _ = coord_run.tx.send(cf);
                            }
                            let asst_msg = persist_abnormal_web_run_close(
                                &coord_state.store,
                                &coord_run,
                                sid_opt.as_deref(),
                                &partial_text,
                                &reasoning,
                                &closed_tools,
                                &improvements_acc,
                                &files_acc,
                                dur,
                                false,
                                &human_msg,
                            );
                            let run_changes_opt = coord_state
                                .store
                                .get_run_change_summary(&coord_run.run_id)
                                .ok()
                                .flatten();
                            let mut payload = json!({
                                "type": "error",
                                "runId": coord_run.run_id,
                                "abnormalEnd": true,
                                "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
                                "durationMs": dur,
                                "message": human_msg,
                                "assistantMessage": asst_msg,
                                "runChanges": run_changes_opt
                            });
                            if let Some(raw) = raw_detail {
                                payload["rawDetail"] = json!(raw);
                            }
                            if let Some(sid) = sid_opt {
                                payload["sessionId"] = json!(sid);
                                payload["dbSessionId"] = json!(sid);
                            }
                            let frame = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.finished = true;
                                s.approvals.clear();
                                s.asks.clear();
                                let f = BroadcastFrame {
                                    seq: s.seq,
                                    event: "error".into(),
                                    payload,
                                    terminal: true,
                                };
                                s.done_frame = Some(f.clone());
                                f
                            } else {
                                BroadcastFrame {
                                    seq: 0,
                                    event: "error".into(),
                                    payload,
                                    terminal: true,
                                }
                            };
                            let _ = coord_run.tx.send(frame);
                            emitted_terminal = true;
                            break;
                        }
                        Some(WebStreamEvent::Info { message }) => {
                            let payload = json!({
                                "type": "raw_log",
                                "runId": coord_run.run_id,
                                "stream": "info",
                                "chunk": message
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "raw_log".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        Some(WebStreamEvent::ModelUsed { model }) => {
                            if let Ok(mut s) = coord_run.snap.lock() {
                                s.actual_model = Some(model);
                            }
                        }
                        None => {
                            // Z1: begitu kanal `ev_tx` tertutup (executor selesai, kembali lebih awal,
                            // atau panik), tidak akan ada lagi event/Done — segera hentikan coordinator
                            // agar run tidak pernah menjadi zombie di `/api/runs/active`.
                            ev_closed = true;
                            break;
                        }
                    }
                }
                app = app_rx.recv(), if !app_closed => {
                    match app {
                        Some(req) => {
                            let cls = crate::security::classify_approval(&req.title, &req.detail);
                            let auto_ok = coord_run
                                .approval_policy
                                .lock()
                                .map(|p| p.is_auto_allowed_for(&req.title, &req.detail))
                                .unwrap_or(false)
                                || (coord_run.approve_all.load(Ordering::SeqCst)
                                    && cls.is_safe_for_run_grant());
                            if auto_ok {
                                let _ = req.reply.send(true);
                                continue;
                            }
                            let aid = format!("appr-{}", uuid::Uuid::new_v4().simple());
                            let title = req.title.clone();
                            let detail = req.detail.clone();
                            let risk = match cls {
                                crate::security::ApprovalClass::DestructiveOrExternal => "high",
                                crate::security::ApprovalClass::WorkspaceWrite
                                | crate::security::ApprovalClass::WorkspaceTestCmd
                                | crate::security::ApprovalClass::BrowserVerify => "low",
                                crate::security::ApprovalClass::WorkspaceShell => "medium",
                            };
                            let approval_obj = json!({
                                "id": aid,
                                "runId": coord_run.run_id,
                                "title": title,
                                "toolName": title,
                                "command": detail,
                                "description": cls.label(),
                                "promptText": "",
                                "detail": detail,
                                "risk": risk,
                                "approvalClass": cls.as_str(),
                                "approvalClassLabel": cls.label(),
                                "isDestructive": !cls.is_safe_for_run_grant(),
                                "createdAt": chrono::Utc::now().to_rfc3339(),
                                "source": "selen"
                            });
                            let payload = json!({
                                "type": "approval_required",
                                "runId": coord_run.run_id,
                                "approval": approval_obj
                            });
                            let aid_for_timeout = aid.clone();
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.approvals.push(PendingApprovalEntry {
                                    id: aid,
                                    payload: approval_obj,
                                    reply: req.reply,
                                });
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "approval_required".into(),
                                payload,
                                terminal: false,
                            });
                            // Fail-closed approval timeout ala Hermes (default 300 detik, dapat diatur via
                            // `SELEN_APPROVAL_TIMEOUT_SECS`; `0` menonaktifkan). Jika operator tidak merespons,
                            // approval otomatis ditolak (`timeout_deny`) agar aksi VPS tidak pernah menggantung/lolos.
                            let timeout_secs = std::env::var("SELEN_APPROVAL_TIMEOUT_SECS")
                                .ok()
                                .and_then(|v| v.trim().parse::<u64>().ok())
                                .unwrap_or(300);
                            if timeout_secs > 0 {
                                let run_ref = Arc::clone(&coord_run);
                                tokio::spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)).await;
                                    let expired = run_ref.snap.lock().ok().and_then(|mut s| {
                                        let pos = s.approvals.iter().position(|e| e.id == aid_for_timeout)?;
                                        Some(s.approvals.remove(pos))
                                    });
                                    if let Some(entry) = expired {
                                        let _ = entry.reply.send(false);
                                        let _ = run_ref
                                            .resolved_tx
                                            .send((entry.id, "timeout_deny".to_string()));
                                    }
                                });
                            }
                        }
                        None => {
                            app_closed = true;
                        }
                    }
                }
                Some((aid, dec)) = resolved_rx.recv() => {
                    let payload = json!({
                        "type": "approval_resolved",
                        "runId": coord_run.run_id,
                        "approvalId": aid,
                        "decision": dec,
                        "resolvedAt": chrono::Utc::now().to_rfc3339()
                    });
                    let seq = if let Ok(mut s) = coord_run.snap.lock() {
                        s.seq += 1;
                        s.seq
                    } else {
                        0
                    };
                    let _ = coord_run.tx.send(BroadcastFrame {
                        seq,
                        event: "approval_resolved".into(),
                        payload,
                        terminal: false,
                    });
                }
                req_opt = ask_rx.recv(), if !ask_closed => {
                    match req_opt {
                        Some(req) => {
                            let aid = format!("ask-{}", uuid::Uuid::new_v4().simple());
                            let ask_obj = json!({
                                "id": aid,
                                "runId": coord_run.run_id,
                                "question": req.question,
                                "choices": req.choices,
                                "context": req.context,
                                "timeoutSecs": req.timeout_secs,
                                "createdAt": chrono::Utc::now().to_rfc3339(),
                            });
                            let payload = json!({
                                "type": "ask_user_required",
                                "runId": coord_run.run_id,
                                "ask": ask_obj
                            });
                            let seq = if let Ok(mut s) = coord_run.snap.lock() {
                                s.seq += 1;
                                s.asks.push(PendingAskEntry {
                                    id: aid,
                                    payload: ask_obj,
                                    reply: req.reply,
                                });
                                s.seq
                            } else {
                                0
                            };
                            let _ = coord_run.tx.send(BroadcastFrame {
                                seq,
                                event: "ask_user_required".into(),
                                payload,
                                terminal: false,
                            });
                        }
                        None => {
                            ask_closed = true;
                        }
                    }
                }
                Some((aid, resp_txt)) = ask_resolved_rx.recv() => {
                    let payload = json!({
                        "type": "ask_user_resolved",
                        "runId": coord_run.run_id,
                        "askId": aid,
                        "response": resp_txt,
                        "resolvedAt": chrono::Utc::now().to_rfc3339()
                    });
                    let seq = if let Ok(mut s) = coord_run.snap.lock() {
                        s.seq += 1;
                        s.seq
                    } else {
                        0
                    };
                    let _ = coord_run.tx.send(BroadcastFrame {
                        seq,
                        event: "ask_user_resolved".into(),
                        payload,
                        terminal: false,
                    });
                }
            }
        }

        if !emitted_terminal {
            let dur = coord_run.started_instant.elapsed().as_millis() as u64;
            let mut closed_frames: Vec<BroadcastFrame> = Vec::new();
            let (sid_opt, partial_text, reasoning, closed_tools, files_acc, improvements_acc) =
                if let Ok(mut s) = coord_run.snap.lock() {
                    let snap = &mut *s;
                    for ev in snap.tool_events.iter_mut() {
                        if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                            ev["status"] = json!("error");
                            ev["summary"] = json!("Terputus sebelum mengirim sinyal selesai");
                            snap.seq += 1;
                            closed_frames.push(BroadcastFrame {
                                seq: snap.seq,
                                event: "tool_event".into(),
                                payload: json!({
                                    "type": "tool_event",
                                    "runId": coord_run.run_id,
                                    "event": ev.clone()
                                }),
                                terminal: false,
                            });
                        }
                    }
                    (
                        snap.session_id.clone(),
                        snap.text.clone(),
                        snap.reasoning.clone(),
                        snap.tool_events.clone(),
                        snap.files.clone(),
                        snap.improvements.clone(),
                    )
                } else {
                    (None, String::new(), String::new(), Vec::new(), Vec::new(), Vec::new())
                };
            for cf in closed_frames {
                let _ = coord_run.tx.send(cf);
            }
            let reason = "executor berakhir sebelum mengirim sinyal selesai (terputus, panik, atau proses berhenti mendadak)";
            let asst_msg = persist_abnormal_web_run_close(
                &coord_state.store,
                &coord_run,
                sid_opt.as_deref(),
                &partial_text,
                &reasoning,
                &closed_tools,
                &improvements_acc,
                &files_acc,
                dur,
                false,
                reason,
            );
            let run_changes_opt = coord_state
                .store
                .get_run_change_summary(&coord_run.run_id)
                .ok()
                .flatten();
            let mut payload = json!({
                "type": "error",
                "runId": coord_run.run_id,
                "abnormalEnd": true,
                "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
                "durationMs": dur,
                "message": "Run berakhir tidak normal sebelum mengirim sinyal selesai.",
                "assistantMessage": asst_msg,
                "runChanges": run_changes_opt
            });
            if let Some(sid) = sid_opt {
                payload["sessionId"] = json!(sid);
                payload["dbSessionId"] = json!(sid);
            }
            let frame = if let Ok(mut s) = coord_run.snap.lock() {
                s.seq += 1;
                s.finished = true;
                s.approvals.clear();
                s.asks.clear();
                let f = BroadcastFrame {
                    seq: s.seq,
                    event: "error".into(),
                    payload,
                    terminal: true,
                };
                s.done_frame = Some(f.clone());
                f
            } else {
                BroadcastFrame {
                    seq: 0,
                    event: "error".into(),
                    payload,
                    terminal: true,
                }
            };
            let _ = coord_run.tx.send(frame);
        }

        // Masa tenggang 120 detik setelah selesai agar tab yang baru refresh tetap
        // mendapat hasil akhir tanpa kehilangan konteks, lalu otomatis dibersihkan.
        let cleanup_state = Arc::clone(&coord_state);
        let cleanup_id = coord_run.run_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            if let Ok(mut runs) = cleanup_state.runs.lock() {
                runs.remove(&cleanup_id);
            }
        });
    });

    if let Ok(mut g) = run.abort_coord.lock() {
        *g = Some(coord_handle.abort_handle());
    }

    let Ok(mut sse) = SseWriter::start(stream).await else {
        return;
    };
    stream_live_frames_on_sse(rx, 0, &mut sse).await;
    let _ = sse.finish().await;
}

async fn stream_live_frames_on_sse(
    mut rx: broadcast::Receiver<BroadcastFrame>,
    min_seq_exclusive: u64,
    sse: &mut SseWriter<'_>,
) {
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(10));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    keepalive.tick().await;

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                if sse.send_keepalive().await.is_err() {
                    break;
                }
            }
            recv = rx.recv() => {
                match recv {
                    Ok(frame) => {
                        if frame.seq <= min_seq_exclusive {
                            continue;
                        }
                        if sse.send_event(&frame.event, &frame.payload).await.is_err() {
                            break;
                        }
                        if frame.terminal {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Ekstrak nama/path berkas yang diterapkan dari preview argumen `ToolStart` atau ringkasan
/// hasil `ToolDone` (`OK: warungku.html ditulis ...` / `OK: warungku.html diedit ...`) untuk
/// menghitung `fileCount` unik pada `/api/runs/active` (v0.5.71).
fn extract_written_file_key(args_preview: &str, result_summary: &str) -> Option<String> {
    let normalize = |raw: &str| -> Option<String> {
        let mut s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
        for prefix in ["OK:", "ok:", "wrote ", "written ", "ditulis ", "edited ", "diedit "] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim();
            }
        }
        if let Some(rest) = s.strip_prefix("path=") {
            s = rest.trim();
        }
        // Ambil token path sebelum spasi / tanda kurung penjelasan (`warungku.html (59640 byte)` -> `warungku.html`)
        let token = s
            .split(|c: char| c.is_whitespace() || c == '(' || c == ',')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(|c| c == '"' || c == '\'' || c == '`' || c == '.');
        if token.is_empty() {
            return None;
        }
        let clean = token.trim_start_matches("./").replace('\\', "/");
        if clean.is_empty() {
            None
        } else {
            Some(clean)
        }
    };
    normalize(args_preview).or_else(|| normalize(result_summary))
}

fn handle_active_runs(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let filter_cwd = req
        .query
        .get("cwd")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|raw| {
            resolve_allowed_workspace(raw, &state.allowed_workspaces)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| {
                    normalize_sandbox_path(Path::new(raw))
                        .to_string_lossy()
                        .to_string()
                })
        });

    let runs_list: Vec<Arc<ActiveRun>> = state
        .runs
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();

    let mut active_items: Vec<(String, Value)> = Vec::new();
    for r in runs_list {
        if let Some(ref target_cwd) = filter_cwd {
            if !paths_match_workspace(&r.cwd, target_cwd) {
                continue;
            }
        }
        let Ok(s) = r.snap.lock() else {
            continue;
        };
        if s.finished {
            continue;
        }
        let pending_approval = s.approvals.first().map(|a| a.payload.clone());
        let mut unique_files: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for p in &s.written_files {
            unique_files.insert(p.clone());
        }
        for f in &s.files {
            let key = f
                .get("relPath")
                .or_else(|| f.get("name"))
                .or_else(|| f.get("id"))
                .and_then(|v| v.as_str())
                .map(|x| x.trim().trim_start_matches("./").replace('\\', "/"))
                .filter(|x| !x.is_empty());
            if let Some(k) = key {
                unique_files.insert(k);
            } else {
                unique_files.insert(format!("delivered-{}", unique_files.len()));
            }
        }
        let file_count = unique_files.len();
        let item = json!({
            "runId": r.run_id,
            "sessionId": s.session_id,
            "dbSessionId": s.session_id,
            "cwd": r.cwd,
            "provider": r.provider,
            "model": r.model,
            "planMode": r.plan_mode,
            "approvalMode": r.approval_mode,
            "prompt": r.prompt_preview,
            "startedAt": r.started_at,
            "elapsedMs": r.started_instant.elapsed().as_millis() as u64,
            "textLength": s.text.len(),
            "toolEventCount": s.tool_events.len(),
            "fileCount": file_count,
            "writtenFiles": s.written_files,
            "pendingApprovalCount": s.approvals.len(),
            "pendingApproval": pending_approval
        });
        active_items.push((r.started_at.clone(), item));
    }
    active_items.sort_by(|a, b| b.0.cmp(&a.0));
    let runs_json: Vec<Value> = active_items.into_iter().map(|(_, v)| v).collect();
    HttpResponse::ok_json(&json!({ "runs": runs_json }))
}

async fn handle_run_reattach_stream(
    run_id: &str,
    stream: &mut tokio::net::TcpStream,
    state: Arc<SharedState>,
) {
    let maybe_run = state
        .runs
        .lock()
        .ok()
        .and_then(|m| m.get(run_id).cloned());
    let Some(run) = maybe_run else {
        let _ = HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Run aktif tidak ditemukan atau sudah selesai."}),
        )
        .write_to(stream)
        .await;
        return;
    };

    // Subscribe SEBELUM membaca snapshot agar tidak ada event yang hilang di jeda antar-keduanya.
    let rx = run.tx.subscribe();
    let (
        snap_seq,
        session_id,
        text,
        reasoning,
        plan_steps,
        tool_events,
        improvements,
        files,
        pending_approvals,
        pending_asks,
        finished,
        done_frame,
    ) = {
        let Ok(s) = run.snap.lock() else {
            let _ = HttpResponse::json_status(
                500,
                "Internal Server Error",
                &json!({"error": "Gagal membaca status run."}),
            )
            .write_to(stream)
            .await;
            return;
        };
        (
            s.seq,
            s.session_id.clone(),
            s.text.clone(),
            s.reasoning.clone(),
            s.plan_steps.clone(),
            s.tool_events.clone(),
            s.improvements.clone(),
            s.files.clone(),
            s.approvals
                .iter()
                .map(|a| a.payload.clone())
                .collect::<Vec<_>>(),
            s.asks
                .iter()
                .map(|a| a.payload.clone())
                .collect::<Vec<_>>(),
            s.finished,
            s.done_frame.clone(),
        )
    };

    let Ok(mut sse) = SseWriter::start(stream).await else {
        return;
    };

    let start_payload = json!({
        "type": "run_start",
        "runId": run.run_id,
        "sessionId": session_id,
        "dbSessionId": session_id,
        "commandPreview": "selen web (reattached)",
        "cwd": run.cwd,
        "approvalMode": run.approval_mode,
        "resumedSessionId": session_id,
        "reattached": true,
        "prompt": run.prompt_preview,
        "startedAt": run.started_at,
        "elapsedMs": run.started_instant.elapsed().as_millis() as u64,
        "source": "selen"
    });
    if sse.send_event("run_start", &start_payload).await.is_err() {
        return;
    }

    if !reasoning.is_empty() {
        let reasoning_payload = json!({
            "type": "reasoning",
            "runId": run.run_id,
            "text": reasoning
        });
        if sse.send_event("reasoning", &reasoning_payload).await.is_err() {
            return;
        }
    }
    if !plan_steps.is_empty() {
        let done_cnt = plan_steps
            .iter()
            .filter(|v| v.get("status").and_then(|s| s.as_str()) == Some("done"))
            .count();
        let plan_payload = json!({
            "type": "plan",
            "runId": run.run_id,
            "steps": plan_steps,
            "done": done_cnt,
            "total": plan_steps.len()
        });
        if sse.send_event("plan", &plan_payload).await.is_err() {
            return;
        }
    }
    if !text.is_empty() {
        let delta_payload = json!({
            "type": "delta",
            "runId": run.run_id,
            "text": text
        });
        if sse.send_event("delta", &delta_payload).await.is_err() {
            return;
        }
    }
    for ev_obj in tool_events {
        let p = json!({
            "type": "tool_event",
            "runId": run.run_id,
            "event": ev_obj
        });
        if sse.send_event("tool_event", &p).await.is_err() {
            return;
        }
    }
    for item in improvements {
        let p = json!({
            "type": "improvement",
            "runId": run.run_id,
            "item": item
        });
        if sse.send_event("improvement", &p).await.is_err() {
            return;
        }
    }
    for f in files {
        let p = json!({
            "type": "file_ready",
            "runId": run.run_id,
            "file": f
        });
        if sse.send_event("file_ready", &p).await.is_err() {
            return;
        }
    }
    for appr in pending_approvals {
        let p = json!({
            "type": "approval_required",
            "runId": run.run_id,
            "approval": appr
        });
        if sse.send_event("approval_required", &p).await.is_err() {
            return;
        }
    }
    for ask_obj in pending_asks {
        let p = json!({
            "type": "ask_user_required",
            "runId": run.run_id,
            "ask": ask_obj
        });
        if sse.send_event("ask_user_required", &p).await.is_err() {
            return;
        }
    }

    if finished {
        if let Some(df) = done_frame {
            let _ = sse.send_event(&df.event, &df.payload).await;
        }
        let _ = sse.finish().await;
        return;
    }

    stream_live_frames_on_sse(rx, snap_seq, &mut sse).await;
    let _ = sse.finish().await;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApproveBody {
    #[serde(default)]
    approval_id: Option<String>,
    decision: String,
}

fn handle_approve(req: &HttpRequest, run_id: &str, state: &SharedState) -> HttpResponse {
    let body: ApproveBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON approval tidak valid."}),
            );
        }
    };
    let raw_dec = body.decision.trim().to_ascii_lowercase();
    let (norm_dec, approved, is_approve_all, is_approve_class, is_revoke) = match raw_dec.as_str() {
        "approve_all" | "allow_all" | "allow_run" => ("approve_all", true, true, false, false),
        "approve_class" | "allow_class" => ("approve_class", true, false, true, false),
        "revoke" | "revoke_grants" => ("revoke_grants", false, false, false, true),
        "approve" | "allow" | "yes" => ("approve", true, false, false, false),
        _ => ("deny", false, false, false, false),
    };
    let req_aid = body
        .approval_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let run = state.runs.lock().ok().and_then(|runs| runs.get(run_id).cloned());
    let Some(run) = run else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Permintaan approval tidak ditemukan atau sudah selesai."}),
        );
    };
    if is_revoke {
        run.approve_all.store(false, Ordering::SeqCst);
        let granted = if let Ok(mut p) = run.approval_policy.lock() {
            p.revoke_run_grants();
            p.granted_class_names()
        } else {
            Vec::new()
        };
        return HttpResponse::ok_json(&json!({
            "ok": true,
            "revoked": true,
            "grantedClasses": granted
        }));
    }
    if is_approve_all {
        run.approve_all.store(true, Ordering::SeqCst);
        if let Ok(mut p) = run.approval_policy.lock() {
            p.grant_all_safe_for_run();
        }
    }

    let popped = run.snap.lock().ok().and_then(|mut s| {
        let idx = match req_aid {
            Some(wanted) => s.approvals.iter().position(|e| e.id == wanted)?,
            None => {
                if s.approvals.is_empty() {
                    return None;
                }
                0
            }
        };
        let primary = s.approvals.remove(idx);
        let primary_title = primary
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let primary_detail = primary
            .payload
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let primary_cls = crate::security::classify_approval(primary_title, primary_detail);
        if is_approve_class {
            if let Ok(mut p) = run.approval_policy.lock() {
                p.grant_class(primary_cls);
            }
        }
        let mut extra = Vec::new();
        if is_approve_all || is_approve_class {
            let mut keep = Vec::new();
            for entry in std::mem::take(&mut s.approvals) {
                let et = entry.payload.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let ed = entry.payload.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                let ec = crate::security::classify_approval(et, ed);
                let auto_resolve = if is_approve_all {
                    ec.is_safe_for_run_grant()
                } else {
                    ec.is_safe_for_run_grant() && ec == primary_cls
                };
                if auto_resolve {
                    extra.push(entry);
                } else {
                    keep.push(entry);
                }
            }
            s.approvals = keep;
        }
        Some((primary, extra))
    });

    match popped {
        Some((primary, extra)) => {
            let aid = primary.id;
            let _ = primary.reply.send(approved);
            let _ = run.resolved_tx.send((aid.clone(), norm_dec.to_string()));
            for other in extra {
                let oid = other.id;
                let _ = other.reply.send(true);
                let _ = run.resolved_tx.send((oid, norm_dec.to_string()));
            }
            let granted = run
                .approval_policy
                .lock()
                .map(|p| p.granted_class_names())
                .unwrap_or_default();
            HttpResponse::ok_json(&json!({
                "ok": true,
                "approved": approved,
                "approvalId": aid,
                "decision": norm_dec,
                "grantedClasses": granted
            }))
        }
        None => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Permintaan approval tidak ditemukan atau sudah selesai."}),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AskAnswerBody {
    #[serde(default)]
    ask_id: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    cancel: bool,
}

fn handle_ask_answer(req: &HttpRequest, run_id: &str, state: &SharedState) -> HttpResponse {
    let body: AskAnswerBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON jawaban klarifikasi tidak valid."}),
            );
        }
    };
    let req_aid = body
        .ask_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let answer_text = if body.cancel {
        String::new()
    } else {
        body.response.unwrap_or_default().trim().to_string()
    };

    let run = state.runs.lock().ok().and_then(|runs| runs.get(run_id).cloned());
    let Some(run) = run else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Pertanyaan klarifikasi tidak ditemukan atau sudah selesai."}),
        );
    };

    let popped = run.snap.lock().ok().and_then(|mut s| {
        let idx = match req_aid {
            Some(wanted) => s.asks.iter().position(|e| e.id == wanted)?,
            None => {
                if s.asks.is_empty() {
                    return None;
                }
                0
            }
        };
        Some(s.asks.remove(idx))
    });

    match popped {
        Some(entry) => {
            let aid = entry.id;
            let _ = entry.reply.send(crate::tools::ask::AskUserAnswer {
                response: answer_text.clone(),
                timed_out: false,
                non_interactive: false,
            });
            let _ = run.ask_resolved_tx.send((aid.clone(), answer_text.clone()));
            HttpResponse::ok_json(&json!({
                "ok": true,
                "askId": aid,
                "response": answer_text
            }))
        }
        None => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Pertanyaan klarifikasi tidak ditemukan atau sudah selesai."}),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SteerBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

fn handle_steer(req: &HttpRequest, run_id: &str, state: &SharedState) -> HttpResponse {
    let body: SteerBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json_status(
                400,
                "Bad Request",
                &json!({"error": "Body JSON koreksi tidak valid."}),
            );
        }
    };
    let msg = body
        .message
        .or(body.text)
        .unwrap_or_default()
        .trim()
        .to_string();
    if msg.is_empty() {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Pesan koreksi tidak boleh kosong."}),
        );
    }
    if msg.chars().count() > 4_000 {
        return HttpResponse::json_status(
            400,
            "Bad Request",
            &json!({"error": "Pesan koreksi terlalu panjang (maks 4.000 karakter)."}),
        );
    }
    let run = state.runs.lock().ok().and_then(|runs| runs.get(run_id).cloned());
    let Some(run) = run else {
        return HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Run aktif tidak ditemukan atau sudah selesai."}),
        );
    };
    let finished = run.snap.lock().map(|s| s.finished).unwrap_or(true);
    if finished {
        return HttpResponse::json_status(
            409,
            "Conflict",
            &json!({"error": "Run sudah selesai; kirim sebagai pesan baru."}),
        );
    }
    if run.steer_tx.send(msg.clone()).is_err() {
        return HttpResponse::json_status(
            409,
            "Conflict",
            &json!({"error": "Kanal koreksi untuk run ini sudah ditutup."}),
        );
    }
    let payload = json!({
        "type": "steer_queued",
        "runId": run.run_id,
        "message": msg,
        "timestamp": chrono::Utc::now().to_rfc3339()
    });
    let seq = if let Ok(mut s) = run.snap.lock() {
        s.seq += 1;
        s.seq
    } else {
        0
    };
    let _ = run.tx.send(BroadcastFrame {
        seq,
        event: "steer_queued".into(),
        payload,
        terminal: false,
    });
    HttpResponse::ok_json(&json!({
        "ok": true,
        "runId": run.run_id,
        "queued": true
    }))
}

/// Z2 (v0.5.69): periksa apakah balasan asisten akhir untuk giliran ini SUDAH tersimpan utuh di SQLite
/// (misalnya ketika `/cancel` tiba di celah sempit sesudah `loop.rs::persist_message` namun sebelum
/// `WebStreamEvent::Done` diterima coordinator). Mencegah duplikasi pesan tuntas dengan penanda batal palsu.
fn is_assistant_reply_already_persisted(
    store: &Store,
    session_id: &str,
    initial_db_msg_count: usize,
    partial_text: &str,
) -> Option<String> {
    let clean_partial = strip_web_step_markers(partial_text);
    let trimmed_partial = clean_partial.trim();
    let last_step_trimmed = partial_text
        .rsplit(WEB_STEP_BREAK_MARKER)
        .next()
        .map(str::trim)
        .unwrap_or(trimmed_partial);
    if session_id.trim().is_empty() || trimmed_partial.is_empty() {
        return None;
    }
    let msgs = store.load_messages(session_id).ok()?;
    if msgs.len() <= initial_db_msg_count {
        return None;
    }
    let last = msgs.last()?;
    if last.role != Role::Assistant {
        return None;
    }
    // Abaikan pesan asisten perantara yang berisi panggilan tool (itu bukan balasan akhir).
    if last
        .content
        .iter()
        .any(|b| matches!(b, crate::providers::Block::ToolUse { .. }))
    {
        return None;
    }
    let db_text = last
        .content
        .iter()
        .filter_map(|b| match b {
            crate::providers::Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    let db_trimmed = db_text.trim();
    if db_trimmed.is_empty() {
        return None;
    }
    if db_trimmed == trimmed_partial
        || db_trimmed == last_step_trimmed
        || db_trimmed.starts_with(trimmed_partial)
        || trimmed_partial.starts_with(db_trimmed)
        || (!last_step_trimmed.is_empty()
            && (db_trimmed.starts_with(last_step_trimmed)
                || last_step_trimmed.starts_with(db_trimmed)))
    {
        Some(db_text)
    } else {
        None
    }
}

/// Kode penutup sintetis untuk run Web yang berakhir secara abnormal (`v0.5.83`, Cacat 3),
/// sejalan dengan filosofi `TOOL_OUTCOME_UNKNOWN` agar sesi tidak pernah berakhir dalam keheningan.
pub const RUN_ENDED_ABNORMALLY_CODE: &str = "RUN_ENDED_ABNORMALLY";

/// Tutup run web yang berakhir tidak normal secara jujur di SQLite (`v0.5.83`, Cacat 3):
/// 1. Bila masih ada panggilan tool menggantung (`Block::ToolUse` tanpa `ToolResult`), tulis dulu
///    penutup sintetis `TOOL_OUTCOME_UNKNOWN` ke SQLite.
/// 2. Simpan pesan penutup sintetis `Role::Assistant` bertanda `[RUN_ENDED_ABNORMALLY]` beserta
///    sebab yang diketahui harness (dan pertahankan keluaran parsial bila sudah sempat teralirkan).
/// 3. Kembalikan objek JSON `assistantMessage` untuk frame SSE `error` & respons HTTP.
#[allow(clippy::too_many_arguments)]
fn persist_abnormal_web_run_close(
    store: &Store,
    ar: &ActiveRun,
    sid_opt: Option<&str>,
    partial_text: &str,
    reasoning: &str,
    tool_events: &[Value],
    improvements: &[Value],
    files: &[Value],
    dur_ms: u64,
    cancelled: bool,
    reason: &str,
) -> Value {
    let clean_partial = strip_web_step_markers(partial_text);
    let clean_reason = reason.trim();
    let reason_disp = if clean_reason.is_empty() {
        "sebab tidak dilaporkan oleh executor"
    } else {
        clean_reason
    };
    let footer = if cancelled {
        format!(
            "> **[{RUN_ENDED_ABNORMALLY_CODE}]** *[Dibatalkan oleh pengguna]* — run dihentikan paksa sebelum tuntas ({reason_disp}). Efek samping pada berkas/server mungkin sudah sebagian terjadi; periksa keadaan nyata workspace atau gunakan `/undo` / Panel Perubahan."
        )
    } else {
        format!(
            "> **[{RUN_ENDED_ABNORMALLY_CODE}]** Run berakhir tidak normal sebelum sinyal selesai tercatat ({reason_disp}). Efek samping pada berkas/server mungkin sudah sebagian terjadi; periksa keadaan nyata workspace atau gunakan `/undo` / Panel Perubahan."
        )
    };
    let persisted_text = if !clean_partial.trim().is_empty() {
        format!("{}\n\n{}", clean_partial.trim_end(), footer)
    } else {
        footer
    };

    if let Some(sid) = sid_opt.filter(|x| !x.trim().is_empty()) {
        if let Ok(mut msgs) = store.load_messages(sid) {
            if let Some(syn_tool_close) =
                crate::agent::context::sanitize_interrupted_messages_with_reason(&mut msgs, reason_disp)
            {
                let _ = store.save_message(sid, &syn_tool_close);
            }
            let already_has_abnormal_close = msgs.last().is_some_and(|m| {
                m.role == Role::Assistant
                    && m.content.iter().any(|b| match b {
                        crate::providers::Block::Text(t) => t.contains(RUN_ENDED_ABNORMALLY_CODE),
                        _ => false,
                    })
            });
            if !already_has_abnormal_close {
                let _ = store.save_message(sid, &Message::text(Role::Assistant, &persisted_text));
            }
        }
    }

    let run_changes_opt = store.get_run_change_summary(&ar.run_id).ok().flatten();
    let mut msg = json!({
        "id": format!("asst-abnormal-{}", uuid::Uuid::new_v4().simple()),
        "role": "assistant",
        "content": persisted_text,
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "model": ar.model,
        "provider": ar.provider,
        "planMode": ar.plan_mode,
        "status": if cancelled { "cancelled" } else { "error" },
        "cancelled": cancelled,
        "abnormalEnd": true,
        "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
        "abnormalReason": reason_disp,
        "durationMs": dur_ms,
        "toolEvents": tool_events,
        "improvements": improvements,
        "files": files,
        "runChanges": run_changes_opt
    });
    if !reasoning.trim().is_empty() {
        msg["reasoning"] = json!(reasoning);
    }
    msg
}

fn handle_cancel(run_id: &str, state: &SharedState) -> HttpResponse {
    let removed = state
        .runs
        .lock()
        .ok()
        .and_then(|mut runs| runs.remove(run_id));
    match removed {
        Some(ar) => {
            // Z2 (v0.5.69): jika run SUDAH tuntas (`s.finished == true`, mis. masih di masa tenggang
            // 120 detik reattach), cancel WAJIB bersifat idempoten — JANGAN menulis ulang, menggandakan,
            // atau menempelkan penanda batal palsu ke SQLite.
            let (already_finished, existing_sid) = ar
                .snap
                .lock()
                .map(|s| (s.finished, s.session_id.clone()))
                .unwrap_or((false, None));
            if already_finished {
                let mut resp_json = json!({
                    "ok": true,
                    "cancelled": false,
                    "alreadyFinished": true
                });
                if let Some(sid) = existing_sid.as_deref().filter(|x| !x.is_empty()) {
                    resp_json["sessionId"] = json!(sid);
                    resp_json["dbSessionId"] = json!(sid);
                }
                return HttpResponse::ok_json(&resp_json);
            }

            ar.abort_exec.abort();
            if let Ok(mut g) = ar.abort_coord.lock() {
                if let Some(h) = g.take() {
                    h.abort();
                }
            }
            let dur = ar.started_instant.elapsed().as_millis() as u64;

            // Cek apakah balasan asisten akhir SUDAH tersimpan di SQLite (celah race antara
            // `persist_message` dan `Done`) SEBELUM memutuskan menulis pesan batal parsial.
            let (sid_opt_pre, initial_count, partial_pre) = ar
                .snap
                .lock()
                .map(|s| (s.session_id.clone(), s.initial_db_msg_count, s.text.clone()))
                .unwrap_or((None, 0, String::new()));
            let persisted_final = sid_opt_pre
                .as_deref()
                .and_then(|sid| {
                    is_assistant_reply_already_persisted(&state.store, sid, initial_count, &partial_pre)
                });

            if let Some(final_db_text) = persisted_final {
                let mut closed_frames: Vec<BroadcastFrame> = Vec::new();
                let (tool_events_acc, improvements_acc, files_acc) =
                    if let Ok(mut s) = ar.snap.lock() {
                        let snap = &mut *s;
                        for ev in snap.tool_events.iter_mut() {
                            if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                                ev["status"] = json!("ok");
                                snap.seq += 1;
                                closed_frames.push(BroadcastFrame {
                                    seq: snap.seq,
                                    event: "tool_event".into(),
                                    payload: json!({
                                        "type": "tool_event",
                                        "runId": ar.run_id,
                                        "event": ev.clone()
                                    }),
                                    terminal: false,
                                });
                            }
                        }
                        (
                            snap.tool_events.clone(),
                            snap.improvements.clone(),
                            snap.files.clone(),
                        )
                    } else {
                        (Vec::new(), Vec::new(), Vec::new())
                    };
                for cf in closed_frames {
                    let _ = ar.tx.send(cf);
                }
                let sid_str = sid_opt_pre.clone().unwrap_or_default();
                let asst_msg = json!({
                    "id": format!("asst-{}", uuid::Uuid::new_v4().simple()),
                    "role": "assistant",
                    "content": final_db_text,
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "model": ar.model,
                    "provider": ar.provider,
                    "planMode": ar.plan_mode,
                    "status": "ok",
                    "durationMs": dur,
                    "exitCode": 0,
                    "toolEvents": tool_events_acc,
                    "improvements": improvements_acc,
                    "files": files_acc
                });
                let done_payload = json!({
                    "type": "done",
                    "runId": ar.run_id,
                    "sessionId": sid_str,
                    "dbSessionId": sid_str,
                    "text": final_db_text,
                    "assistantMessage": asst_msg,
                    "exitCode": 0,
                    "durationMs": dur
                });
                let frame = if let Ok(mut s) = ar.snap.lock() {
                    s.seq += 1;
                    s.finished = true;
                    s.approvals.clear();
                    s.asks.clear();
                    let f = BroadcastFrame {
                        seq: s.seq,
                        event: "done".into(),
                        payload: done_payload,
                        terminal: true,
                    };
                    s.done_frame = Some(f.clone());
                    f
                } else {
                    BroadcastFrame {
                        seq: 0,
                        event: "done".into(),
                        payload: done_payload,
                        terminal: true,
                    }
                };
                let _ = ar.tx.send(frame);

                let mut resp_json = json!({
                    "ok": true,
                    "cancelled": false,
                    "alreadyFinished": true,
                    "durationMs": dur
                });
                if !sid_str.is_empty() {
                    resp_json["sessionId"] = json!(sid_str);
                    resp_json["dbSessionId"] = json!(sid_str);
                }
                return HttpResponse::ok_json(&resp_json);
            }

            let mut closed_frames: Vec<BroadcastFrame> = Vec::new();
            let (sid_opt, partial_text, reasoning, closed_tools, files_acc, improvements_acc) =
                if let Ok(mut s) = ar.snap.lock() {
                    let snap = &mut *s;
                    for ev in snap.tool_events.iter_mut() {
                        if ev.get("status").and_then(|v| v.as_str()) == Some("running") {
                            ev["status"] = json!("error");
                            ev["summary"] = json!("Dibatalkan oleh pengguna");
                            snap.seq += 1;
                            closed_frames.push(BroadcastFrame {
                                seq: snap.seq,
                                event: "tool_event".into(),
                                payload: json!({
                                    "type": "tool_event",
                                    "runId": ar.run_id,
                                    "event": ev.clone()
                                }),
                                terminal: false,
                            });
                        }
                    }
                    (
                        snap.session_id.clone(),
                        snap.text.clone(),
                        snap.reasoning.clone(),
                        snap.tool_events.clone(),
                        snap.files.clone(),
                        snap.improvements.clone(),
                    )
                } else {
                    (None, String::new(), String::new(), Vec::new(), Vec::new(), Vec::new())
                };
            for cf in closed_frames {
                let _ = ar.tx.send(cf);
            }

            // B2 + v0.5.83 (Cacat 3): SELALU simpan penutup sintetis jujur `[RUN_ENDED_ABNORMALLY]`
            // ke SQLite (serta tutup dangling ToolUse dengan `TOOL_OUTCOME_UNKNOWN`) meskipun
            // keluaran parsial masih kosong (mis. run dibunuh paksa saat sibuk di loop tool).
            let assistant_msg = persist_abnormal_web_run_close(
                &state.store,
                &ar,
                sid_opt.as_deref(),
                &partial_text,
                &reasoning,
                &closed_tools,
                &improvements_acc,
                &files_acc,
                dur,
                true,
                "dihentikan paksa lewat pembatalan run",
            );

            let run_changes_opt = state
                .store
                .get_run_change_summary(&ar.run_id)
                .ok()
                .flatten();
            let mut payload = json!({
                "type": "error",
                "runId": ar.run_id,
                "cancelled": true,
                "abnormalEnd": true,
                "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
                "durationMs": dur,
                "message": "Dibatalkan oleh pengguna.",
                "assistantMessage": assistant_msg.clone(),
                "runChanges": run_changes_opt
            });
            if let Some(sid) = sid_opt.as_deref().filter(|x| !x.is_empty()) {
                payload["sessionId"] = json!(sid);
                payload["dbSessionId"] = json!(sid);
            }
            let frame = if let Ok(mut s) = ar.snap.lock() {
                s.seq += 1;
                s.finished = true;
                s.approvals.clear();
                s.asks.clear();
                let f = BroadcastFrame {
                    seq: s.seq,
                    event: "error".into(),
                    payload,
                    terminal: true,
                };
                s.done_frame = Some(f.clone());
                f
            } else {
                BroadcastFrame {
                    seq: 0,
                    event: "error".into(),
                    payload,
                    terminal: true,
                }
            };
            let _ = ar.tx.send(frame);

            let mut resp_json = json!({
                "ok": true,
                "cancelled": true,
                "abnormalEnd": true,
                "abnormalCode": RUN_ENDED_ABNORMALLY_CODE,
                "durationMs": dur,
                "assistantMessage": assistant_msg,
                "runChanges": run_changes_opt
            });
            if let Some(sid) = sid_opt.as_deref().filter(|x| !x.is_empty()) {
                resp_json["sessionId"] = json!(sid);
                resp_json["dbSessionId"] = json!(sid);
            }
            HttpResponse::ok_json(&resp_json)
        }
        None => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Run tidak ditemukan."}),
        ),
    }
}

fn try_serve_ui_dir_file(ui_dir: &Path, rel: &str) -> Option<HttpResponse> {
    if rel.is_empty() || rel.contains("..") || rel.starts_with('/') || rel.contains('\\') {
        return None;
    }
    let root = normalize_sandbox_path(ui_dir);
    let candidate = ui_dir.join(rel);
    if !candidate.is_file() {
        return None;
    }
    let canon = normalize_sandbox_path(&candidate);
    if !canon.starts_with(&root) {
        return None;
    }
    let bytes = std::fs::read(&canon).ok()?;
    let (ctype, cache) = guess_mime_and_cache(rel);
    Some(HttpResponse::ok_bytes(ctype, bytes, cache))
}

fn guess_mime_and_cache(path: &str) -> (&'static str, &'static str) {
    let low = path.to_ascii_lowercase();
    let is_immutable = low.contains("/_app/immutable/");
    let static_cache = if is_immutable {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };
    if low.ends_with(".html") {
        ("text/html; charset=utf-8", "no-cache, no-store, must-revalidate")
    } else if low.ends_with(".js") || low.ends_with(".mjs") {
        if low.ends_with("/sw.js") || low == "sw.js" {
            ("text/javascript; charset=utf-8", "no-cache, no-store, must-revalidate")
        } else {
            ("text/javascript; charset=utf-8", static_cache)
        }
    } else if low.ends_with(".css") {
        ("text/css; charset=utf-8", static_cache)
    } else if low.ends_with(".webmanifest") {
        ("application/manifest+json; charset=utf-8", "public, max-age=3600")
    } else if low.ends_with(".json") {
        ("application/json; charset=utf-8", "no-cache")
    } else if low.ends_with(".svg") {
        ("image/svg+xml", "public, max-age=86400")
    } else if low.ends_with(".png") {
        ("image/png", "public, max-age=86400")
    } else if low.ends_with(".woff2") {
        ("font/woff2", static_cache)
    } else if low.ends_with(".woff") {
        ("font/woff", static_cache)
    } else if low.ends_with(".ico") {
        ("image/x-icon", "public, max-age=86400")
    } else {
        ("application/octet-stream", "no-cache")
    }
}

fn percent_encode_simple(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_registry_evicts_oldest_fifo() {
        let mut reg = DownloadRegistry::with_capacity(3);
        for i in 1..=4 {
            reg.insert(
                format!("f{i}"),
                RegisteredDownload {
                    path: PathBuf::from(format!("/tmp/f{i}.txt")),
                    name: format!("f{i}.txt"),
                    mime_type: "text/plain".into(),
                },
            );
        }
        assert!(reg.get("f1").is_none(), "entri tertua f1 harus dieviksi FIFO");
        assert!(reg.get("f2").is_some());
        assert!(reg.get("f3").is_some());
        assert!(reg.get("f4").is_some());
    }

    #[test]
    fn login_rate_limiter_locks_after_8_failures_and_clears_on_success() {
        let mut lim = LoginRateLimiter::default();
        let now = Instant::now();
        for _ in 0..8 {
            assert!(lim.check_locked("203.0.113.10", now).is_none());
            lim.record_failure("203.0.113.10", now);
        }
        assert!(lim.check_locked("203.0.113.10", now).is_some());
        // IP lain tidak ikut terkunci
        assert!(lim.check_locked("203.0.113.11", now).is_none());
        lim.clear("203.0.113.10");
        assert!(lim.check_locked("203.0.113.10", now).is_none());
    }

    #[test]
    fn strip_web_step_markers_converts_step_breaks_to_clean_paragraphs() {
        let raw = format!(
            "Langkah 1 selesai.{WEB_STEP_BREAK_MARKER}Langkah 2 berjalan.{WEB_STEP_BREAK_MARKER}Langkah 3."
        );
        let clean = strip_web_step_markers(&raw);
        assert_eq!(clean, "Langkah 1 selesai.\n\nLangkah 2 berjalan.\n\nLangkah 3.");
        assert!(!clean.contains('\u{2063}'));
    }

    #[test]
    fn embedded_spa_contains_live_step_timeline_ui() {
        let js = crate::web::ui_assets::lookup_embedded("/_app/immutable/nodes/2.CsDuP7Aq.js")
            .expect("nodes/2.CsDuP7Aq.js harus ada di webui-spa.bin");
        let js_txt = String::from_utf8_lossy(js);
        assert!(js_txt.contains("live-steps-wrap"));
        assert!(js_txt.contains("live-step-now-head"));

        let css = crate::web::ui_assets::lookup_embedded("/_app/immutable/assets/2.HXIHmbT4.css")
            .expect("2.HXIHmbT4.css harus ada di webui-spa.bin");
        let css_txt = String::from_utf8_lossy(css);
        assert!(css_txt.contains(".live-steps-wrap"));
        assert!(css_txt.contains(".live-step-pulse"));
    }
}
