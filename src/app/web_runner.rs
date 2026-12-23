//! Runner CLI untuk `selen web` (Tahap W3-B + v0.5.42):
//! Menghubungkan server HTTP/SSE + SvelteKit SPA tertanam (`selencode::web::server`)
//! ke engine agent asli (`run_turn_ui_mode`, `Approver::channel`, `run_background_review`,
//! live `Config` untuk `/api/models` + `/api/providers`, dan SQLite `Store`).

use super::{make_review_provider, make_routed_provider};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use selencode::agent::context::{
    resolve_effective_context_limit, sanitize_interrupted_messages,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::ui::UiEvent;
use selencode::agent::{run_background_review, run_turn_ui_mode};
use selencode::config::{self, Config};
use selencode::providers::openai::fetch_models_with_context;
use selencode::providers::router::RouterTelemetry;
use selencode::security::{ApprovalRequest, Approver};
use selencode::store::Store;
use selencode::tools::send_file::WebDeliveredFile;
use selencode::tools::{default_registry_with_shell, Ctx};
use selencode::web::launcher::{
    build_display_urls, candidate_ports, detect_lan_ipv4, format_startup_banner, try_open_browser,
    LaunchEnvironment, DEFAULT_WEB_PORT, FALLBACK_PORT_SPAN,
};
use selencode::web::server::{
    start_web_server_with_config, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use std::io::{self, BufRead, IsTerminal};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

struct NativeWebExecutor {
    cfg: Arc<Mutex<Config>>,
    store: Arc<Store>,
    default_auto_approve: bool,
}

#[async_trait]
impl WebChatExecutor for NativeWebExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let mut cfg_snap = self
            .cfg
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Config::empty());
        if let Some(raw_eff) = req.reasoning_effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let low = raw_eff.to_ascii_lowercase();
            if matches!(low.as_str(), "auto" | "off" | "none" | "default") {
                cfg_snap.agent.reasoning_effort = None;
            } else if let Some(norm) = selencode::config::normalize_reasoning_effort(raw_eff) {
                cfg_snap.agent.reasoning_effort = Some(norm);
            }
        }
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
                let _ = self
                    .store
                    .update_session_provider(existing, &prov_name, &pcfg.model);
                let mut loaded = self.store.load_messages(existing).unwrap_or_default();
                if let Some(syn) = sanitize_interrupted_messages(&mut loaded) {
                    let _ = self.store.save_message(existing, &syn);
                }
                // v0.5.53: jangan perlakukan setiap pesan lanjutan aktif di Web UI (mis. "Lanjutkan"
                // atau "Kirim kesini") sebagai sesi dingin `is_resumed_session = true`, karena itu
                // mengaktifkan `lean_resume` yang meringkas hasil tool/skill baru saja & memecah cache!
                // Hanya aktifkan mode cold-resume bila riwayat memang sudah besar (>60 pesan atau >28k token).
                let cold_resume = loaded.len() > 60
                    || selencode::agent::context::estimate_tokens(&loaded) > 28_000;
                (existing.to_string(), loaded, cold_resume)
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

        // Biarkan `run_turn_ui_mode` menginisialisasi & menyimpan System Prompt progressive
        // yang ramping (identik dengan TUI/Plain/Telegram, < 2.000 token & cache-friendly).
        let registry = default_registry_with_shell(&cfg_snap.shell);

        let effective_auto_approve = req.auto_approve || self.default_auto_approve;
        let mut ctx = Ctx::new(req.cwd.clone(), effective_auto_approve);
        ctx.approver = Arc::new(Approver::channel(effective_auto_approve, approvals));
        let model_ctx_cache = self.store.load_model_context_cache();
        ctx.context_limit_tokens = resolve_effective_context_limit(
            pcfg.context_limit,
            model_ctx_cache.get(&pcfg.model).copied(),
            cfg_snap.agent.context_limit_tokens,
            &pcfg.model,
        );
        ctx.store = Some(Arc::clone(&self.store));
        ctx.session_id = Some(session_id.clone());
        ctx.active_run_id = Some(req.run_id.clone());
        ctx.guard = cfg_snap.guard.clone();
        ctx.tool_budget = cfg_snap.tool_budget.clone();
        ctx.skills = cfg_snap.skills.clone();
        ctx.auto_skills = cfg_snap.agent.auto_skills;
        ctx.self_correct = cfg_snap.agent.self_correct;
        ctx.router_telemetry = Some(Arc::clone(&telemetry));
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
        let (file_tx, mut file_rx) = mpsc::channel::<WebDeliveredFile>(16);
        ctx.ui_tx = Some(ui_tx.clone());
        ctx.web_file_tx = Some(file_tx);
        ctx.steer_rx = req.steer_rx;
        if let Some(ask_tx) = req.ask_tx {
            let timeout = cfg_snap.ask.timeout_secs.max(10);
            ctx.asker = Arc::new(selencode::tools::ask::UserAsker::channel(ask_tx));
            ctx.ask_timeout_secs = timeout;
        }
        let forward_events = events.clone();
        let fwd_task = tokio::spawn(async move {
            let mut ui_done = false;
            let mut file_done = false;
            // v0.5.73: pisahkan teks antar-langkah (sebelum vs sesudah panggilan tool) memakai
            // pemisah langkah bersih agar pembaruan 1 kalimat tidak menyatu tanpa spasi/baris baru
            // di Web UI, dan UI bisa menonjolkan pembaruan terbaru secara visual.
            let mut saw_text_since_tool = false;
            let mut needs_step_break = false;
            while !(ui_done && file_done) {
                tokio::select! {
                    ev = ui_rx.recv(), if !ui_done => {
                        match ev {
                            Some(UiEvent::Token(t)) => {
                                if !t.is_empty() {
                                    if needs_step_break {
                                        if t.trim().is_empty() {
                                            continue;
                                        }
                                        let _ = forward_events
                                            .send(WebStreamEvent::Delta {
                                                text: selencode::web::server::WEB_STEP_BREAK_MARKER
                                                    .to_string(),
                                            })
                                            .await;
                                        needs_step_break = false;
                                        saw_text_since_tool = true;
                                    } else if !t.trim().is_empty() {
                                        saw_text_since_tool = true;
                                    }
                                    let _ = forward_events.send(WebStreamEvent::Delta { text: t }).await;
                                }
                            }
                            Some(UiEvent::ReasoningDelta(t)) => {
                                let _ = forward_events.send(WebStreamEvent::Reasoning { text: t }).await;
                            }
                            Some(UiEvent::PlanSteps(steps)) => {
                                let _ = forward_events.send(WebStreamEvent::Plan { steps }).await;
                            }
                            Some(UiEvent::ToolStart { name, args }) => {
                                if saw_text_since_tool {
                                    needs_step_break = true;
                                    saw_text_since_tool = false;
                                }
                                let _ = forward_events
                                    .send(WebStreamEvent::ToolEvent {
                                        name,
                                        status: "running".into(),
                                        summary: args,
                                    })
                                    .await;
                            }
                            Some(UiEvent::ToolDone {
                                name,
                                summary,
                                is_error,
                            }) => {
                                let _ = forward_events
                                    .send(WebStreamEvent::ToolEvent {
                                        name,
                                        status: if is_error { "error" } else { "done" }.into(),
                                        summary,
                                    })
                                    .await;
                            }
                            Some(UiEvent::Error(msg)) => {
                                let _ = forward_events
                                    .send(WebStreamEvent::Error { message: msg })
                                    .await;
                            }
                            Some(UiEvent::Info(msg)) => {
                                let _ = forward_events
                                    .send(WebStreamEvent::Info { message: msg })
                                    .await;
                            }
                            Some(_) => {}
                            None => {
                                ui_done = true;
                            }
                        }
                    }
                    f = file_rx.recv(), if !file_done => {
                        match f {
                            Some(file) => {
                                let _ = forward_events
                                    .send(WebStreamEvent::FileReady { file })
                                    .await;
                            }
                            None => {
                                file_done = true;
                            }
                        }
                    }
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
                if let Some(served) = telemetry
                    .lock()
                    .ok()
                    .and_then(|g| g.last_served_model.clone())
                    .filter(|m| !m.trim().is_empty() && m != &pcfg.model)
                {
                    let _ = events
                        .send(WebStreamEvent::ModelUsed { model: served })
                        .await;
                }
                // Z1 (v0.5.69): kirim `Done` SEGERA setelah giliran utama tuntas agar siklus hidup
                // run langsung ditutup, `/api/runs/active` kosong dalam milidetik, dan pemilih model
                // bebas. Selena Improvement (`run_background_review`) dijalankan benar-benar di latar
                // (`tokio::spawn` dengan timeout keras) agar tidak pernah memblokir/menahan run aktif;
                // hasil improvement tetap tersimpan di `review_runs` dan menempel inline di bawah pesan pemicu.
                let _ = events
                    .send(WebStreamEvent::Done {
                        session_id: session_id.clone(),
                        final_text,
                    })
                    .await;

                if let Some(rev_prov) =
                    make_review_provider(&cfg_snap, &prov_name, &pcfg, Arc::clone(&provider))
                {
                    let bg_cfg = cfg_snap.clone();
                    let bg_store = Arc::clone(&self.store);
                    let bg_cwd = req.cwd.clone();
                    let bg_sid = session_id;
                    let bg_msgs = messages;
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(90),
                            run_background_review(
                                rev_prov,
                                &bg_cfg,
                                &bg_store,
                                &bg_cwd,
                                &bg_sid,
                                &bg_msgs,
                                true,
                            ),
                        )
                        .await;
                    });
                }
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_web_server_cli(
    host: String,
    port: Option<u16>,
    token: Option<String>,
    token_file: Option<String>,
    rotate_token: bool,
    ui_dir: Option<String>,
    workspace: Option<String>,
    no_open: bool,
    auto_yes: bool,
) -> Result<()> {
    let (cfg, _) = config::load_or_empty()?;
    let config_path = config::global_config_path();
    let store = Arc::new(Store::open()?);
    let resolved_token_file = token_file
        .filter(|p| !p.trim().is_empty())
        .or_else(|| {
            std::env::var("SELEN_WEBUI_TOKEN_FILE")
                .ok()
                .filter(|p| !p.trim().is_empty())
        });

    if rotate_token {
        let new_tok = selencode::web::auth::generate_random_token_hex();
        let revoked = store.revoke_all_web_auth_sessions().unwrap_or(0);
        if let Some(tf) = resolved_token_file.as_deref() {
            let p = PathBuf::from(tf);
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&p, format!("{new_tok}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
            println!(
                "Token web baru (256-bit) telah ditulis ke {} (izin 0600). {} sesi lama dicabut. Restart service selen web untuk mengaktifkan.",
                p.display(),
                revoked
            );
        } else {
            println!("{new_tok}");
            eprintln!(
                "({revoked} sesi web lama dicabut. Simpan token di atas ke SELEN_WEBUI_TOKEN atau --token-file lalu restart selen web.)"
            );
        }
        return Ok(());
    }

    let default_ws = match workspace.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => PathBuf::from(w),
        None => std::env::current_dir()?,
    };
    let effective_token = token
        .filter(|t| !t.trim().is_empty())
        .or_else(|| std::env::var("SELEN_WEBUI_TOKEN").ok().filter(|t| !t.trim().is_empty()))
        .or_else(|| {
            resolved_token_file.as_deref().and_then(|tf| {
                std::fs::read_to_string(tf)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
        });
    let host_trimmed = host.trim();
    let host_norm = if host_trimmed.eq_ignore_ascii_case("localhost") || host_trimmed.is_empty() {
        "127.0.0.1"
    } else {
        host_trimmed
    };
    let bind_ip: IpAddr = host_norm
        .parse()
        .map_err(|e| anyhow!("alamat host tidak valid '{host}': {e}"))?;
    let ports = candidate_ports(port);
    let explicit_port = port.is_some();
    let initial_port = ports.first().copied().unwrap_or(DEFAULT_WEB_PORT);

    let mut web_cfg = WebServerConfig::from_config(
        SocketAddr::new(bind_ip, initial_port),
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

    let has_token = web_cfg.auth_token.is_some();
    let shared_cfg = Arc::new(Mutex::new(cfg));
    let exec = Arc::new(NativeWebExecutor {
        cfg: Arc::clone(&shared_cfg),
        store: Arc::clone(&store),
        default_auto_approve: auto_yes,
    });

    let mut handle_opt = None;
    let mut last_err = None;
    for candidate in &ports {
        let mut attempt_cfg = web_cfg.clone();
        attempt_cfg.bind_addr = SocketAddr::new(bind_ip, *candidate);
        match start_web_server_with_config(
            attempt_cfg,
            Arc::clone(&store),
            Arc::clone(&exec) as Arc<dyn WebChatExecutor>,
            Arc::clone(&shared_cfg),
            config_path.clone(),
        )
        .await
        {
            Ok(h) => {
                handle_opt = Some(h);
                break;
            }
            Err(e) => {
                let is_in_use = e
                    .downcast_ref::<io::Error>()
                    .is_some_and(|ioe| ioe.kind() == io::ErrorKind::AddrInUse);
                if !explicit_port && is_in_use {
                    last_err = Some(e);
                    continue;
                }
                if explicit_port && is_in_use {
                    return Err(anyhow!(
                        "Port {candidate} sedang dipakai proses lain. Gunakan --port <lain> atau jalankan `selen web` tanpa --port untuk pemilihan otomatis."
                    ));
                }
                return Err(e);
            }
        }
    }
    let handle = match handle_opt {
        Some(h) => h,
        None => {
            let detail = last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "semua port kandidat sedang dipakai".to_string());
            return Err(anyhow!(
                "Gagal membuka port Web UI ({}..={}): {detail}",
                DEFAULT_WEB_PORT,
                DEFAULT_WEB_PORT + FALLBACK_PORT_SPAN
            ));
        }
    };

    let lan_ip = if bind_ip.is_unspecified() {
        detect_lan_ipv4()
    } else {
        None
    };
    let urls = build_display_urls(handle.addr, lan_ip);
    let fallback_from =
        (!explicit_port && handle.addr.port() != DEFAULT_WEB_PORT).then_some(DEFAULT_WEB_PORT);
    let banner = format_startup_banner(
        env!("CARGO_PKG_VERSION"),
        selencode::web::ui_assets::embedded_file_count(),
        &urls,
        &default_ws,
        has_token,
        bind_ip.is_unspecified(),
        fallback_from,
    );
    println!("{banner}");

    let launch_env = LaunchEnvironment::detect();
    if no_open {
        println!(
            "Auto-open dimatikan (--no-open). Buka di browser: {}",
            urls.local_url
        );
    } else {
        match try_open_browser(&urls.local_url, &launch_env) {
            Some(prog) => {
                println!("Membuka browser otomatis ({prog}) -> {}", urls.local_url);
            }
            None => {
                println!("Buka di browser: {}", urls.local_url);
            }
        }
    }

    let mut quit_rx = if io::stdin().is_terminal() {
        println!(
            "Perintah cepat: ketik [o] + Enter untuk buka browser lagi, [q] + Enter atau Ctrl+C untuk berhenti."
        );
        let (tx, rx) = mpsc::channel::<()>(1);
        let open_url = urls.local_url.clone();
        let open_env = launch_env;
        std::thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(raw) = line else {
                    let _ = tx.blocking_send(());
                    break;
                };
                match raw.trim().to_ascii_lowercase().as_str() {
                    "o" | "open" => match try_open_browser(&open_url, &open_env) {
                        Some(prog) => println!("Membuka browser ({prog}) -> {open_url}"),
                        None => {
                            println!("Tidak ada browser GUI terdeteksi. Buka manual: {open_url}")
                        }
                    },
                    "q" | "quit" | "exit" => {
                        let _ = tx.blocking_send(());
                        break;
                    }
                    "" => {}
                    _ => println!("Perintah dikenal: [o] buka browser, [q] berhenti."),
                }
            }
        });
        Some(rx)
    } else {
        println!("Tekan Ctrl+C untuk berhenti.");
        None
    };

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        if let Some(rx) = quit_rx.as_mut() {
            tokio::select! {
                res = tokio::signal::ctrl_c() => { res?; }
                _ = sigterm.recv() => {}
                _ = rx.recv() => {}
            }
        } else {
            tokio::select! {
                res = tokio::signal::ctrl_c() => { res?; }
                _ = sigterm.recv() => {}
            }
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(rx) = quit_rx.as_mut() {
            tokio::select! {
                res = tokio::signal::ctrl_c() => {
                    res?;
                }
                _ = rx.recv() => {}
            }
        } else {
            tokio::signal::ctrl_c().await?;
        }
    }
    println!("\nMenghentikan Selen Web UI...");
    handle.shutdown().await;
    Ok(())
}
