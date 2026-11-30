//! Server HTTP/1.1 + SSE native untuk `selen web` (Tahap W3-B, v0.5.40).

use crate::config::Config;
use crate::providers::{Block, Message, Role};
use crate::security::{ApprovalRequest, normalize_sandbox_path};
use crate::store::Store;
use crate::web::auth::{
    build_auth_status, build_login_cookie, build_logout_cookie, constant_time_eq, evaluate_auth,
    AuthDecision,
};
use crate::web::http::{read_http_request, HttpRequest, HttpResponse, SseWriter};
use crate::web::ui_assets;
use crate::web::workspace::{
    discover_allowed_workspaces, resolve_allowed_workspace, AllowedWorkspace,
};
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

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
    pub model: Option<String>,
    pub plan_mode: bool,
    pub auto_approve: bool,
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
    Done {
        session_id: String,
        final_text: String,
    },
    Error {
        message: String,
    },
}

/// Kontrak eksekusi chat untuk `selen web` agar runner produksi (`web_runner.rs`)
/// dan tes integrasi (`tests/v0540_selen_web_pwa.rs`) berbagi server HTTP/SSE yang sama persis.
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

struct ActiveRun {
    abort: tokio::task::AbortHandle,
    approvals: HashMap<String, oneshot::Sender<bool>>,
}

struct SharedState {
    cfg: WebServerConfig,
    allowed_workspaces: Vec<AllowedWorkspace>,
    store: Arc<Store>,
    executor: Arc<dyn WebChatExecutor>,
    runs: Mutex<HashMap<String, ActiveRun>>,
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
    let listener = TcpListener::bind(cfg.bind_addr).await?;
    let addr = listener.local_addr()?;
    let allowed_workspaces = discover_allowed_workspaces(
        &cfg.default_workspace,
        &cfg.extra_workspaces,
        cfg.env_allowed_workspaces.as_deref(),
    );
    let state = Arc::new(SharedState {
        cfg,
        allowed_workspaces,
        store,
        executor,
        runs: Mutex::new(HashMap::new()),
    });

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, peer_addr)) = accepted else { continue; };
                    let st = Arc::clone(&state);
                    tokio::spawn(async move {
                        let req = match read_http_request(&mut stream, peer_addr).await {
                            Ok(Some(r)) => r,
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
    let decision = evaluate_auth(
        &req.path,
        req.peer_addr.ip(),
        &req.headers,
        state.cfg.auth_token.as_deref(),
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
            };
            let _ = resp.write_to(stream).await;
            return;
        }
        AuthDecision::UnauthorizedApi401 => {
            let resp = HttpResponse::json_status(
                401,
                "Unauthorized",
                &json!({"error": "Autentikasi diperlukan."}),
            );
            let _ = resp.write_to(stream).await;
            return;
        }
        AuthDecision::RedirectLogin303 => {
            let next = if req.path.starts_with('/') {
                req.path.as_str()
            } else {
                "/"
            };
            let loc = format!("/login?next={}", percent_encode_simple(next));
            let _ = HttpResponse::redirect(&loc).write_to(stream).await;
            return;
        }
        AuthDecision::AllowLocalhost
        | AuthDecision::AllowAuthenticated
        | AuthDecision::AllowPublicAsset => {}
    }

    // Streaming SSE endpoint
    if req.method == "POST" && req.path == "/api/chat/stream" {
        handle_chat_stream(req, stream, state).await;
        return;
    }

    let resp = route_request(&req, &state);
    let _ = resp.write_to(stream).await;
}

fn route_request(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/auth/status") => {
            let info = build_auth_status(
                req.peer_addr.ip(),
                &req.headers,
                state.cfg.auth_token.as_deref(),
            );
            HttpResponse::ok_json(&serde_json::to_value(info).unwrap_or_else(|_| json!({})))
        }
        ("POST", "/api/auth/login") => handle_login(req, state),
        ("POST", "/api/auth/logout") => {
            HttpResponse::ok_json(&json!({"ok": true}))
                .with_header("Set-Cookie", build_logout_cookie())
        }
        ("GET", "/api/status") => handle_status(req, state),
        ("GET", "/api/sessions") => handle_list_sessions(req, state),
        ("POST", "/api/sessions/new") => handle_new_session(req, state),
        ("GET", p) if p.starts_with("/api/sessions/") => {
            let id = p.trim_start_matches("/api/sessions/").trim();
            handle_session_detail(id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/approve") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/approve");
            handle_approve(req, run_id, state)
        }
        ("POST", p) if p.starts_with("/api/runs/") && p.ends_with("/cancel") => {
            let run_id = p
                .trim_start_matches("/api/runs/")
                .trim_end_matches("/cancel");
            handle_cancel(run_id, state)
        }
        ("GET", "/login") => serve_static_or_fallback(
            state.cfg.ui_dir.as_deref(),
            "login.html",
            "text/html; charset=utf-8",
            "no-cache",
            ui_assets::LOGIN_HTML.as_bytes(),
        ),
        ("GET", "/manifest.webmanifest") => serve_static_or_fallback(
            state.cfg.ui_dir.as_deref(),
            "manifest.webmanifest",
            "application/manifest+json; charset=utf-8",
            "public, max-age=3600",
            ui_assets::MANIFEST_JSON.as_bytes(),
        ),
        ("GET", "/sw.js") => serve_static_or_fallback(
            state.cfg.ui_dir.as_deref(),
            "sw.js",
            "text/javascript; charset=utf-8",
            "no-cache",
            ui_assets::SERVICE_WORKER_JS.as_bytes(),
        ),
        ("GET", "/favicon.svg") => serve_static_or_fallback(
            state.cfg.ui_dir.as_deref(),
            "favicon.svg",
            "image/svg+xml",
            "public, max-age=86400",
            ui_assets::FAVICON_SVG.as_bytes(),
        ),
        ("GET", "/") | ("GET", "/index.html") => serve_static_or_fallback(
            state.cfg.ui_dir.as_deref(),
            "index.html",
            "text/html; charset=utf-8",
            "no-cache",
            ui_assets::INDEX_HTML.as_bytes(),
        ),
        ("GET", p) if state.cfg.ui_dir.is_some() => {
            let rel = p.trim_start_matches('/');
            if let Some(resp) = try_serve_ui_dir_file(state.cfg.ui_dir.as_deref().unwrap(), rel) {
                resp
            } else {
                HttpResponse::not_found()
            }
        }
        _ => HttpResponse::not_found(),
    }
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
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
        return HttpResponse::json_status(
            401,
            "Unauthorized",
            &json!({"error": "Token tidak valid."}),
        );
    }
    let is_https = req
        .headers
        .get("x-forwarded-proto")
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    HttpResponse::ok_json(&json!({"ok": true, "authenticated": true}))
        .with_header("Set-Cookie", build_login_cookie(expected, is_https))
}

fn handle_status(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let auth = build_auth_status(
        req.peer_addr.ip(),
        &req.headers,
        state.cfg.auth_token.as_deref(),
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
        .filter(|(s, _, _)| s.cwd == default_ws)
        .count();

    HttpResponse::ok_json(&json!({
        "connected": true,
        "mode": "native-rust-selen-web",
        "version": env!("CARGO_PKG_VERSION"),
        "sandboxDir": default_ws,
        "activeProvider": state.cfg.active_provider,
        "activeModel": state.cfg.active_model,
        "keyConfigured": state.cfg.key_configured,
        "models": state.cfg.models,
        "allowedWorkspaces": state.allowed_workspaces,
        "auth": auth,
        "sqliteSessionCount": all_sessions.len(),
        "sandboxSessionCount": sandbox_count,
        "capabilities": {
            "streaming": true,
            "multiSessionDb": true,
            "interactiveApproval": true,
            "planModeFlag": true,
            "cancelRun": true,
            "pwa": true,
            "nativeRust": true
        }
    }))
}

fn handle_list_sessions(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    let scope = req
        .query
        .get("scope")
        .map(|s| s.as_str())
        .unwrap_or("workspace");
    let workspace_filter = if scope == "all" {
        None
    } else if let Some(raw_ws) = req.query.get("workspace").filter(|s| !s.trim().is_empty()) {
        match resolve_allowed_workspace(raw_ws, &state.allowed_workspaces) {
            Ok(canon) => Some(canon.to_string_lossy().to_string()),
            Err(msg) => {
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
        }
    } else {
        Some(
            normalize_sandbox_path(&state.cfg.default_workspace)
                .to_string_lossy()
                .to_string(),
        )
    };

    let all = state
        .store
        .list_all_sessions_with_counts(200)
        .unwrap_or_default();
    let sessions: Vec<Value> = all
        .into_iter()
        .filter(|(s, _, _)| match &workspace_filter {
            Some(ws) => s.cwd == *ws,
            None => true,
        })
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
                "inSandbox": in_allowed,
                "resumable": in_allowed
            })
        })
        .collect();

    HttpResponse::ok_json(&json!({ "sessions": sessions }))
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
                return HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}));
            }
        },
        None => normalize_sandbox_path(&state.cfg.default_workspace),
    };
    let title = body
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "(sesi baru)".to_string());
    match state.store.create_session(
        &cwd.to_string_lossy(),
        &state.cfg.active_provider,
        &state.cfg.active_model,
        &title,
    ) {
        Ok(id) => HttpResponse::ok_json(&json!({
            "id": id,
            "cwd": cwd.to_string_lossy(),
            "title": title
        })),
        Err(e) => HttpResponse::json_status(
            500,
            "Internal Server Error",
            &json!({"error": e.to_string()}),
        ),
    }
}

fn handle_session_detail(session_id: &str, state: &SharedState) -> HttpResponse {
    let Ok(Some(info)) = state.store.session_by_id(session_id) else {
        return HttpResponse::not_found();
    };
    let raw_msgs = state.store.load_messages(&info.id).unwrap_or_default();
    let messages = project_messages_for_web(&raw_msgs);
    let mut improvements: Vec<Value> = Vec::new();
    if let Ok(rows) = state.store.list_session_improvements(&info.id) {
        for (idx, (rid, report, ts)) in rows.into_iter().enumerate() {
            let clean = report
                .trim()
                .strip_prefix("💾 Selena improvement:")
                .map(str::trim)
                .unwrap_or_else(|| report.trim())
                .to_string();
            improvements.push(json!({
                "id": format!("imp-review-{rid}-{idx}"),
                "timestamp": ts,
                "text": clean,
                "rawLine": format!("💾 Selena improvement: {clean}")
            }));
        }
    }
    let in_allowed = resolve_allowed_workspace(&info.cwd, &state.allowed_workspaces).is_ok();
    HttpResponse::ok_json(&json!({
        "session": {
            "id": info.id,
            "title": info.title,
            "cwd": info.cwd,
            "provider": info.provider,
            "model": info.model,
            "createdAt": info.created_at,
            "inSandbox": in_allowed,
            "resumable": in_allowed,
            "messages": messages,
            "improvements": improvements
        }
    }))
}

fn project_messages_for_web(raw: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for (idx, m) in raw.iter().enumerate() {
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
        out.push(json!({
            "id": format!("m-{idx}"),
            "role": role,
            "content": text
        }));
    }
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatStreamBody {
    message: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    plan_mode: bool,
    #[serde(default)]
    approval_mode: Option<String>,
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
    if body.message.trim().is_empty() {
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
                let _ = HttpResponse::json_status(403, "Forbidden", &json!({"error": msg}))
                    .write_to(stream)
                    .await;
                return;
            }
        },
        None => normalize_sandbox_path(&state.cfg.default_workspace),
    };

    let run_id = format!("run-{}", uuid::Uuid::new_v4().simple());
    let auto_approve = body
        .approval_mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("auto"))
        .unwrap_or(false);

    let (ev_tx, mut ev_rx) = mpsc::channel::<WebStreamEvent>(128);
    let (app_tx, mut app_rx) = mpsc::channel::<ApprovalRequest>(16);

    let chat_req = WebChatRequest {
        run_id: run_id.clone(),
        message: body.message,
        session_id: body.session_id,
        cwd,
        model: body.model,
        plan_mode: body.plan_mode,
        auto_approve,
    };

    let exec = Arc::clone(&state.executor);
    let join = tokio::spawn(async move {
        exec.run_chat(chat_req, ev_tx, app_tx).await;
    });
    let abort = join.abort_handle();
    if let Ok(mut runs) = state.runs.lock() {
        runs.insert(
            run_id.clone(),
            ActiveRun {
                abort,
                approvals: HashMap::new(),
            },
        );
    }

    let Ok(mut sse) = SseWriter::start(stream).await else {
        if let Ok(mut runs) = state.runs.lock() {
            if let Some(ar) = runs.remove(&run_id) {
                ar.abort.abort();
            }
        }
        return;
    };

    let mut ev_closed = false;
    let mut app_closed = false;
    while !(ev_closed && app_closed) {
        tokio::select! {
            ev = ev_rx.recv(), if !ev_closed => {
                match ev {
                    Some(WebStreamEvent::Start { run_id: rid, session_id }) => {
                        if sse.send_json(&json!({"type":"start","runId":rid,"sessionId":session_id})).await.is_err() { break; }
                    }
                    Some(WebStreamEvent::Delta { text }) => {
                        if sse.send_json(&json!({"type":"delta","runId":run_id,"text":text})).await.is_err() { break; }
                    }
                    Some(WebStreamEvent::ToolEvent { name, status, summary }) => {
                        if sse.send_json(&json!({"type":"tool_event","runId":run_id,"event":{"name":name,"status":status,"summary":summary}})).await.is_err() { break; }
                    }
                    Some(WebStreamEvent::Improvement { id, text, raw_line }) => {
                        if sse.send_json(&json!({"type":"improvement","runId":run_id,"item":{"id":id,"text":text,"rawLine":raw_line}})).await.is_err() { break; }
                    }
                    Some(WebStreamEvent::Done { session_id, final_text }) => {
                        let _ = sse.send_json(&json!({"type":"done","runId":run_id,"sessionId":session_id,"text":final_text})).await;
                        break;
                    }
                    Some(WebStreamEvent::Error { message }) => {
                        let _ = sse.send_json(&json!({"type":"error","runId":run_id,"message":message})).await;
                        break;
                    }
                    None => {
                        ev_closed = true;
                    }
                }
            }
            app = app_rx.recv(), if !app_closed => {
                match app {
                    Some(req) => {
                        let aid = format!("appr-{}", uuid::Uuid::new_v4().simple());
                        let title = req.title.clone();
                        let detail = req.detail.clone();
                        if let Ok(mut runs) = state.runs.lock() {
                            if let Some(ar) = runs.get_mut(&run_id) {
                                ar.approvals.insert(aid.clone(), req.reply);
                            }
                        }
                        if sse.send_json(&json!({
                            "type": "approval_required",
                            "runId": run_id,
                            "approval": { "id": aid, "title": title, "detail": detail }
                        })).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        app_closed = true;
                    }
                }
            }
        }
    }

    let _ = sse.finish().await;
    if let Ok(mut runs) = state.runs.lock() {
        runs.remove(&run_id);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApproveBody {
    approval_id: String,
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
    let approved = matches!(
        body.decision.trim().to_ascii_lowercase().as_str(),
        "approve" | "approve_all" | "allow" | "yes"
    );
    let tx = state
        .runs
        .lock()
        .ok()
        .and_then(|mut runs| runs.get_mut(run_id).and_then(|r| r.approvals.remove(&body.approval_id)));
    match tx {
        Some(reply) => {
            let _ = reply.send(approved);
            HttpResponse::ok_json(&json!({"ok": true, "approved": approved}))
        }
        None => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Permintaan approval tidak ditemukan atau sudah selesai."}),
        ),
    }
}

fn handle_cancel(run_id: &str, state: &SharedState) -> HttpResponse {
    let removed = state
        .runs
        .lock()
        .ok()
        .and_then(|mut runs| runs.remove(run_id));
    match removed {
        Some(ar) => {
            ar.abort.abort();
            HttpResponse::ok_json(&json!({"ok": true, "cancelled": true}))
        }
        None => HttpResponse::json_status(
            404,
            "Not Found",
            &json!({"error": "Run tidak ditemukan."}),
        ),
    }
}

fn serve_static_or_fallback(
    ui_dir: Option<&Path>,
    rel_name: &str,
    content_type: &str,
    cache_control: &str,
    fallback: &[u8],
) -> HttpResponse {
    if let Some(dir) = ui_dir {
        if let Some(resp) = try_serve_ui_dir_file(dir, rel_name) {
            return resp;
        }
    }
    HttpResponse::ok_bytes(content_type, fallback.to_vec(), cache_control)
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
    if low.ends_with(".html") {
        ("text/html; charset=utf-8", "no-cache")
    } else if low.ends_with(".js") || low.ends_with(".mjs") {
        ("text/javascript; charset=utf-8", "public, max-age=3600")
    } else if low.ends_with(".css") {
        ("text/css; charset=utf-8", "public, max-age=3600")
    } else if low.ends_with(".webmanifest") {
        (
            "application/manifest+json; charset=utf-8",
            "public, max-age=3600",
        )
    } else if low.ends_with(".json") {
        ("application/json; charset=utf-8", "no-cache")
    } else if low.ends_with(".svg") {
        ("image/svg+xml", "public, max-age=86400")
    } else if low.ends_with(".png") {
        ("image/png", "public, max-age=86400")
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
