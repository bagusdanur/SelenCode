//! Tes integrasi menyeluruh v0.5.40 — Fase W3-B (`selen web` native + PWA di dalam binary Rust):
//! 1. Penyajian PWA (`/`, `/manifest.webmanifest`, `/sw.js`, `/favicon.svg`), `/api/status`,
//!    allowlist workspace, dan pembacaan riwayat `review_runs` -> `session.improvements`.
//! 2. Penegakan autentikasi non-localhost (`403` tanpa token, `303 /login` & `401` sebelum login,
//!    login cookie `HttpOnly` + `Authorization: Bearer`, sementara aset PWA tetap `200`).
//! 3. Penjaga allowlist workspace menolak path di luar allowlist (`403`) dan menerima workspace sah (`200`).
//! 4. Streaming SSE penuh `POST /api/chat/stream` + dialog approval interaktif 2-arah via
//!    `POST /api/runs/:runId/approve` + event `💾 Selena improvement:` in-process.
//! 5. Penjaga regresi prompt awal ramping agent utama (`< 2.000` token) tetap tak tersentuh.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen_v0540_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct MockWebExecutor {
    require_approval: bool,
}

#[async_trait]
impl WebChatExecutor for MockWebExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let sid = req
            .session_id
            .clone()
            .unwrap_or_else(|| "sess-web-mock".to_string());
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::ToolEvent {
                name: "run_shell".into(),
                status: "running".into(),
                summary: "echo hi".into(),
            })
            .await;

        if self.require_approval && !req.auto_approve {
            let (tx, rx) = oneshot::channel();
            let _ = approvals
                .send(ApprovalRequest {
                    title: "Jalankan run_shell".into(),
                    detail: "echo hi".into(),
                    reply: tx,
                })
                .await;
            let allowed = rx.await.unwrap_or(false);
            if !allowed {
                let _ = events
                    .send(WebStreamEvent::Error {
                        message: "Ditolak pengguna".into(),
                    })
                    .await;
                return;
            }
        }

        let _ = events
            .send(WebStreamEvent::ToolEvent {
                name: "run_shell".into(),
                status: "done".into(),
                summary: "exit code: 0".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Delta {
                text: format!("Halo dari selen web: {}", req.message),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Improvement {
                id: "imp-live-1".into(),
                text: "Skill 'deploy' patched".into(),
                raw_line: "💾 Selena improvement: Skill 'deploy' patched".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: sid,
                final_text: format!("Halo dari selen web: {}", req.message),
            })
            .await;
    }
}

fn make_cfg(default_ws: PathBuf, extra: Vec<String>, token: Option<String>) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: default_ws,
        extra_workspaces: extra,
        env_allowed_workspaces: None,
        auth_token: token,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "ag/gemini-4-neon-high".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ag/gemini-4-neon-high".into(),
            label: "ag/gemini-4-neon-high".into(),
        }],
    }
}

#[tokio::test]
async fn selen_web_serves_pwa_assets_and_status_with_workspaces() {
    let root = temp_dir("pwa_status");
    let ws1 = root.join("sandbox");
    let ws2 = root.join("proj-a");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let ws1_str = selencode::security::normalize_sandbox_path(&ws1)
        .to_string_lossy()
        .to_string();
    let sid = store
        .create_session(&ws1_str, "router", "ag/gemini-4-neon-high", "Sesi Web W3")
        .unwrap();
    store
        .save_message(&sid, &Message::text(Role::User, "Cek status"))
        .unwrap();
    store
        .save_message(&sid, &Message::text(Role::Assistant, "Semua beres!"))
        .unwrap();
    store
        .record_review_call_with_reason(
            &sid,
            &ws1_str,
            "ag/gemini-4-neon-high",
            "💾 Selena improvement: Skill 'deploy' patched",
            true,
            1200,
            80,
            0,
            0,
            2,
            "ev-w3",
            1,
            1,
            "initial",
            "",
        )
        .unwrap();

    let handle = start_web_server(
        make_cfg(ws1.clone(), vec![ws2.to_string_lossy().to_string()], None),
        Arc::clone(&store),
        Arc::new(MockWebExecutor {
            require_approval: false,
        }),
    )
    .await
    .unwrap();

    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. HTML utama (SvelteKit SPA tertanam Lunar Slate) + manifest + SW + favicon
    let html = client.get(&base).send().await.unwrap().text().await.unwrap();
    assert!(
        html.contains("<title>Selen")
            && html.contains("/manifest.webmanifest")
            && html.contains("/_app/immutable/")
    );

    let man_resp = client.get(format!("{base}/manifest.webmanifest")).send().await.unwrap();
    assert_eq!(man_resp.status().as_u16(), 200);
    let man: Value = man_resp.json().await.unwrap();
    assert_eq!(man["short_name"], "Selen");
    assert_eq!(man["display"], "standalone");

    let sw_resp = client.get(format!("{base}/sw.js")).send().await.unwrap();
    assert_eq!(sw_resp.status().as_u16(), 200);
    let sw_txt = sw_resp.text().await.unwrap();
    assert!(sw_txt.contains("skipWaiting") && sw_txt.contains("/api/"));

    let fav = client.get(format!("{base}/favicon.svg")).send().await.unwrap();
    assert_eq!(fav.status().as_u16(), 200);

    // 2. /api/status memuat capabilities PWA + nativeRust + 2 allowedWorkspaces
    let st: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["mode"], "native-rust-selen-web");
    assert_eq!(st["capabilities"]["pwa"], true);
    assert_eq!(st["capabilities"]["nativeRust"], true);
    assert_eq!(st["allowedWorkspaces"].as_array().unwrap().len(), 2);

    // 3. /api/sessions/:id mengembalikan pesan + improvements dari tabel review_runs
    let detail: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["session"]["messages"].as_array().unwrap().len(), 2);
    // v0.5.68: catatan Selena improvement menempel inline di bawah pesan asisten pemicunya (bukan strip mengambang top-level).
    assert!(detail["session"]["improvements"].as_array().unwrap().is_empty());
    let imps = detail["session"]["messages"][1]["improvements"]
        .as_array()
        .unwrap();
    assert_eq!(imps.len(), 1);
    assert_eq!(imps[0]["text"], "Skill 'deploy' patched");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn selen_web_enforces_non_localhost_auth_and_login_cookie_flow() {
    let root = temp_dir("auth_flow");
    let ws = root.join("sandbox");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Kasus A: tanpa SELEN_WEBUI_TOKEN -> non-localhost WAJIB 403, aset PWA tetap 200
    let h_unconf = start_web_server(
        make_cfg(ws.clone(), vec![], None),
        Arc::clone(&store),
        Arc::new(MockWebExecutor {
            require_approval: false,
        }),
    )
    .await
    .unwrap();
    let base_a = format!("http://{}", h_unconf.addr);
    assert_eq!(
        no_redirect.get(format!("{base_a}/api/status")).send().await.unwrap().status().as_u16(),
        200
    );
    assert_eq!(
        no_redirect
            .get(format!("{base_a}/api/status"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );
    assert_eq!(
        no_redirect
            .get(format!("{base_a}/manifest.webmanifest"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    h_unconf.shutdown().await;

    // Kasus B: dengan SELEN_WEBUI_TOKEN -> non-localhost `/` = 303 /login, `/api/status` = 401, login -> 200
    let h_auth = start_web_server(
        make_cfg(ws.clone(), vec![], Some("secret-w3-token".into())),
        Arc::clone(&store),
        Arc::new(MockWebExecutor {
            require_approval: false,
        }),
    )
    .await
    .unwrap();
    let base_b = format!("http://{}", h_auth.addr);

    let r_root = no_redirect
        .get(format!("{base_b}/"))
        .header("CF-Connecting-IP", "1.2.3.4")
        .send()
        .await
        .unwrap();
    assert_eq!(r_root.status().as_u16(), 303);
    assert!(r_root
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("/login"));

    assert_eq!(
        no_redirect
            .get(format!("{base_b}/api/status"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );

    // Login salah -> 401
    assert_eq!(
        no_redirect
            .post(format!("{base_b}/api/auth/login"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .json(&json!({"token": "salah"}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );

    // Login benar -> 200 + Set-Cookie selen_auth -> request non-localhost berikutnya 200
    let r_login = no_redirect
        .post(format!("{base_b}/api/auth/login"))
        .header("CF-Connecting-IP", "1.2.3.4")
        .json(&json!({"token": "secret-w3-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_login.status().as_u16(), 200);
    let set_cookie = r_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    // Audit S1 & S3: cookie sesi berisi ID sesi acak (BUKAN token master!), HttpOnly + Secure + SameSite=Lax.
    assert!(
        set_cookie.starts_with("selen_auth=")
            && !set_cookie.contains("secret-w3-token")
            && set_cookie.contains("HttpOnly")
            && set_cookie.contains("Secure")
            && set_cookie.contains("SameSite=Lax"),
        "Set-Cookie wajib ID sesi acak (bukan token master) berflag HttpOnly+Secure+SameSite=Lax: {set_cookie}"
    );
    let cookie_pair = set_cookie.split(';').next().unwrap();

    assert_eq!(
        no_redirect
            .get(format!("{base_b}/api/status"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .header("Cookie", cookie_pair)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        no_redirect
            .get(format!("{base_b}/api/status"))
            .header("CF-Connecting-IP", "1.2.3.4")
            .header("Authorization", "Bearer secret-w3-token")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    h_auth.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn selen_web_blocks_workspace_traversal_outside_allowlist() {
    let root = temp_dir("allowlist");
    let ws_ok = root.join("allowed");
    let ws_bad = root.join("forbidden");
    std::fs::create_dir_all(&ws_ok).unwrap();
    std::fs::create_dir_all(&ws_bad).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());

    let handle = start_web_server(
        make_cfg(ws_ok.clone(), vec![], None),
        Arc::clone(&store),
        Arc::new(MockWebExecutor {
            require_approval: false,
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // Di luar allowlist -> 403
    let r_bad_list = client
        .get(format!("{base}/api/sessions"))
        .query(&[("scope", "workspace"), ("workspace", &ws_bad.to_string_lossy().to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_list.status().as_u16(), 403);

    let r_bad_chat = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({"message": "hi", "cwd": ws_bad.to_string_lossy()}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_chat.status().as_u16(), 403);

    // Di dalam allowlist -> 200
    let r_ok_list = client
        .get(format!("{base}/api/sessions"))
        .query(&[("scope", "workspace"), ("workspace", &ws_ok.to_string_lossy().to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok_list.status().as_u16(), 200);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn selen_web_sse_streaming_chat_interactive_approval_and_improvement() {
    let root = temp_dir("sse_chat");
    let ws = root.join("sandbox");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());

    let handle = start_web_server(
        make_cfg(ws.clone(), vec![], None),
        Arc::clone(&store),
        Arc::new(MockWebExecutor {
            require_approval: true,
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "uji streaming",
            "cwd": ws.to_string_lossy(),
            "approvalMode": "interactive"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut saw_delta = false;
    let mut saw_approval = false;
    let mut saw_improvement = false;
    let mut saw_done = false;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.unwrap();
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf.find("\n\n") {
            let frame = buf[..pos].to_string();
            buf = buf[pos + 2..].to_string();
            if let Some(json_str) = frame.lines().find_map(|l| l.strip_prefix("data: ")) {
                let ev: Value = serde_json::from_str(json_str).unwrap();
                match ev["type"].as_str().unwrap_or("") {
                    "approval_required" => {
                        saw_approval = true;
                        let run_id = ev["runId"].as_str().unwrap().to_string();
                        let aid = ev["approval"]["id"].as_str().unwrap().to_string();
                        let c2 = client.clone();
                        let b2 = base.clone();
                        tokio::spawn(async move {
                            let r = c2
                                .post(format!("{b2}/api/runs/{run_id}/approve"))
                                .json(&json!({"approvalId": aid, "decision": "approve"}))
                                .send()
                                .await
                                .unwrap();
                            assert_eq!(r.status().as_u16(), 200);
                        });
                    }
                    "delta" => {
                        if ev["text"].as_str().unwrap_or("").contains("uji streaming") {
                            saw_delta = true;
                        }
                    }
                    "improvement" => {
                        if ev["item"]["rawLine"]
                            .as_str()
                            .unwrap_or("")
                            .contains("💾 Selena improvement: Skill 'deploy' patched")
                        {
                            saw_improvement = true;
                        }
                    }
                    "done" => {
                        saw_done = true;
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(saw_approval, "event approval_required wajib terkirim via SSE");
    assert!(saw_delta, "event delta wajib terkirim sesudah approval");
    assert!(saw_improvement, "event improvement wajib terkirim via SSE");
    assert!(saw_done, "event done wajib menutup stream SSE");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0540() {
    let dir = temp_dir("lean_v0540");
    let reg = default_registry();
    let all_specs = reg.specs();
    let simple_ts = select_initial_toolsets(
        "buat file hello.txt berisi Halo Dunia",
        &dir,
        false,
        TurnMode::Execute,
    );
    let simple_specs = active_tool_specs(&reg, &simple_ts, TurnMode::Execute);
    let sys = build_system_prompt(&dir, &simple_specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo Dunia"),
    ];
    let bd = analyze_token_breakdown(&msgs, &simple_specs, all_specs.len());
    assert!(bd.total_tokens() < 2_000, "total={}", bd.total_tokens());
    let _ = std::fs::remove_dir_all(&dir);
}
