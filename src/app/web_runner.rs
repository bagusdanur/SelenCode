//! Runner CLI untuk `selen web` (Tahap W3-B + v0.5.42):
//! Menghubungkan server HTTP/SSE + SvelteKit SPA tertanam (`selencode::web::server`)
//! ke engine agent asli (`run_turn_ui_mode`, `Approver::channel`, `run_background_review`,
//! live `Config` untuk `/api/models` + `/api/providers`, dan SQLite `Store`).

use super::{make_review_provider, make_routed_provider};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use selencode::agent::context::{build_system_prompt, infer_model_context_limit};
use selencode::agent::plan::TurnMode;
use selencode::agent::ui::UiEvent;
use selencode::agent::{run_background_review, run_turn_ui_mode};
use selencode::config::{self, Config};
use selencode::providers::openai::fetch_models_with_context;
use selencode::providers::router::RouterTelemetry;
use selencode::providers::{Message, Role};
use selencode::security::{ApprovalRequest, Approver};
use selencode::store::Store;
use selencode::tools::{default_registry_with_shell, Ctx};
use selencode::web::server::{
    start_web_server_with_config, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

struct NativeWebExecutor {
    cfg: Arc<Mutex<Config>>,
    store: Arc<Store>,
}

#[async_trait]
impl WebChatExecutor for NativeWebExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let cfg_snap = self
            .cfg
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Config::empty());
        let prov_override = req
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (prov_name, mut pcfg, api_key) = match cfg_snap.resolve_provider(prov_override) {
            Ok(v) => v,
            Err(e) => {
                let _ = events
                    .send(WebStreamEvent::Error {
                        message: format!("Provider belum siap: {e}"),
                    })
                    .await;
                return;
            }
        };
        if let Some(m) = req.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            pcfg.model = m.to_string();
        }
        let telemetry = Arc::new(std::sync::Mutex::new(RouterTelemetry::default()));
        let provider = match make_routed_provider(
            &cfg_snap,
            &prov_name,
            &pcfg,
            &api_key,
            Arc::clone(&telemetry),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = events
                    .send(WebStreamEvent::Error {
                        message: format!("Gagal membuat provider: {e}"),
                    })
                    .await;
                return;
            }
        };

        let cwd_str = req.cwd.to_string_lossy().to_string();
        let (session_id, mut messages, is_resumed) = match req
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(existing) => {
                let loaded = self.store.load_messages(existing).unwrap_or_default();
                (existing.to_string(), loaded, true)
            }
            None => {
                let title = selencode::store::summarize_prompt_title(&req.message);
                match self
                    .store
                    .create_session(&cwd_str, &prov_name, &pcfg.model, &title)
                {
                    Ok(id) => (id, Vec::new(), false),
                    Err(e) => {
                        let _ = events
                            .send(WebStreamEvent::Error {
                                message: format!("Gagal membuat sesi baru: {e}"),
                            })
                            .await;
                        return;
                    }
                }
            }
        };

        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: session_id.clone(),
            })
            .await;

        let registry = default_registry_with_shell(&cfg_snap.shell);
        if messages.is_empty() {
            let sys = build_system_prompt(&req.cwd, &registry.specs());
            messages.push(Message::text(Role::System, sys));
        }

        let mut ctx = Ctx::new(req.cwd.clone(), req.auto_approve);
        ctx.approver = Arc::new(Approver::channel(req.auto_approve, approvals));
        ctx.context_limit_tokens =
            pcfg.context_limit
                .unwrap_or_else(|| infer_model_context_limit(&pcfg.model));
        ctx.store = Some(Arc::clone(&self.store));
        ctx.session_id = Some(session_id.clone());
        ctx.guard = cfg_snap.guard.clone();
        ctx.tool_budget = cfg_snap.tool_budget.clone();
        ctx.skills = cfg_snap.skills.clone();
        ctx.auto_skills = cfg_snap.agent.auto_skills;
        ctx.self_correct = cfg_snap.agent.self_correct;
        ctx.router_telemetry = Some(telemetry);
        ctx.memory_cfg = cfg_snap.memory.clone();
        ctx.is_resumed_session = is_resumed;
        ctx.context_cfg = cfg_snap.context.clone();
        ctx.web_cfg = cfg_snap.web.clone();
        if let Ok(mut extra) = ctx.extra_workspaces.write() {
            *extra = cfg_snap
                .sandbox
                .extra_workspaces
                .iter()
                .map(PathBuf::from)
                .collect();
        }

        let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(128);
        ctx.ui_tx = Some(ui_tx.clone());
        let forward_events = events.clone();
        let fwd_task = tokio::spawn(async move {
            while let Some(ev) = ui_rx.recv().await {
                match ev {
                    UiEvent::Token(t) => {
                        let _ = forward_events.send(WebStreamEvent::Delta { text: t }).await;
                    }
                    UiEvent::ToolStart { name, args } => {
                        let _ = forward_events
                            .send(WebStreamEvent::ToolEvent {
                                name,
                                status: "running".into(),
                                summary: args,
                            })
                            .await;
                    }
                    UiEvent::ToolDone {
                        name,
                        summary,
                        is_error,
                    } => {
                        let _ = forward_events
                            .send(WebStreamEvent::ToolEvent {
                                name,
                                status: if is_error { "error" } else { "done" }.into(),
                                summary,
                            })
                            .await;
                    }
                    UiEvent::Error(msg) => {
                        let _ = forward_events
                            .send(WebStreamEvent::Error { message: msg })
                            .await;
                    }
                    _ => {}
                }
            }
        });

        let mode = if req.plan_mode {
            TurnMode::Plan
        } else {
            TurnMode::Execute
        };
        let turn_res = run_turn_ui_mode(
            Arc::clone(&provider),
            &registry,
            &ctx,
            &mut messages,
            &req.message,
            cfg_snap.agent.max_steps,
            ui_tx,
            mode,
        )
        .await;
        drop(ctx);
        let _ = fwd_task.await;

        match turn_res {
            Ok(final_text) => {
                if let Some(rev_prov) =
                    make_review_provider(&cfg_snap, &prov_name, &pcfg, Arc::clone(&provider))
                {
                    if let Ok(Some(outcome)) = run_background_review(
                        rev_prov,
                        &cfg_snap,
                        &self.store,
                        &req.cwd,
                        &session_id,
                        &messages,
                        true,
                    )
                    .await
                    {
                        if let Some(rep) = outcome.report_message {
                            let clean = rep
                                .trim()
                                .strip_prefix("💾 Selena improvement:")
                                .map(str::trim)
                                .unwrap_or_else(|| rep.trim())
                                .to_string();
                            let _ = events
                                .send(WebStreamEvent::Improvement {
                                    id: format!("imp-live-{}", uuid::Uuid::new_v4().simple()),
                                    text: clean.clone(),
                                    raw_line: format!("💾 Selena improvement: {clean}"),
                                })
                                .await;
                        }
                    }
                }
                let _ = events
                    .send(WebStreamEvent::Done {
                        session_id,
                        final_text,
                    })
                    .await;
            }
            Err(e) => {
                let _ = events
                    .send(WebStreamEvent::Error {
                        message: e.to_string(),
                    })
                    .await;
            }
        }
    }
}

pub(crate) async fn run_web_server_cli(
    host: String,
    port: u16,
    token: Option<String>,
    ui_dir: Option<String>,
    workspace: Option<String>,
) -> Result<()> {
    let (cfg, _) = config::load_or_empty()?;
    let config_path = config::global_config_path();
    let store = Arc::new(Store::open()?);
    let default_ws = match workspace.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => PathBuf::from(w),
        None => std::env::current_dir()?,
    };
    let effective_token = token
        .filter(|t| !t.trim().is_empty())
        .or_else(|| std::env::var("SELEN_WEBUI_TOKEN").ok().filter(|t| !t.trim().is_empty()));
    let bind_addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| anyhow!("alamat bind tidak valid '{host}:{port}': {e}"))?;

    let mut web_cfg = WebServerConfig::from_config(
        bind_addr,
        default_ws.clone(),
        &cfg,
        effective_token,
        ui_dir.map(PathBuf::from),
    );

    if let Ok((_, pcfg, key)) = cfg.resolve_provider(None) {
        if pcfg.kind == "openai" && !key.trim().is_empty() {
            if let Some(base_url) = pcfg.base_url.as_deref() {
                if let Ok(remote) = fetch_models_with_context(base_url, &key).await {
                    let mut opts: Vec<WebModelOption> = remote
                        .into_iter()
                        .map(|(id, _)| WebModelOption {
                            label: id.clone(),
                            id,
                        })
                        .collect();
                    if !opts.is_empty() {
                        if !web_cfg.active_model.is_empty()
                            && !opts.iter().any(|o| o.id == web_cfg.active_model)
                        {
                            opts.insert(
                                0,
                                WebModelOption {
                                    id: web_cfg.active_model.clone(),
                                    label: web_cfg.active_model.clone(),
                                },
                            );
                        }
                        web_cfg.models = opts;
                    }
                }
            }
        }
    }

    let shared_cfg = Arc::new(Mutex::new(cfg));
    let exec = Arc::new(NativeWebExecutor {
        cfg: Arc::clone(&shared_cfg),
        store: Arc::clone(&store),
    });
    let auth_state = if web_cfg.auth_token.is_some() {
        "token aktif (wajib login non-localhost)"
    } else {
        "tanpa token (akses non-localhost diblokir 403)"
    };
    let handle =
        start_web_server_with_config(web_cfg, store, exec, shared_cfg, config_path).await?;
    println!(
        "Selen Web UI native (v{}, {} aset SPA tertanam) berjalan di http://{}",
        env!("CARGO_PKG_VERSION"),
        selencode::web::ui_assets::embedded_file_count(),
        handle.addr
    );
    println!("Workspace default: {}", default_ws.display());
    println!("Keamanan: {auth_state}");
    println!("Tekan Ctrl+C untuk berhenti.");

    tokio::signal::ctrl_c().await?;
    println!("\nMenghentikan Selen Web UI...");
    handle.shutdown().await;
    Ok(())
}
