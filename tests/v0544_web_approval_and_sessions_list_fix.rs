//! Tes integrasi regresi v0.5.44:
//! 1. Daftar sesi `GET /api/sessions` (tab Workspace & Semua) dan `GET /api/status`
//!    wajib mengembalikan seluruh sesi SQLite + `messageCount` + `counts` akurat
//!    (memperbaiki bug SQL `MAX(m.created_at)` -> `MAX(m.ts)` di `Store::list_all_sessions_with_counts`).
//! 2. Endpoint `POST /api/runs/:runId/approve` wajib menerima payload SvelteKit UI
//!    `{"decision":"approve"|"deny"|"approve_all"}` TANPA `approvalId`, memancarkan
//!    SSE `approval_resolved`, dan meneruskan keputusan ke `Approver::channel`.
//! 3. Penjaga prompt awal ramping agent utama (`< 2.000` token) tetap tak tersentuh.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::security::{normalize_sandbox_path, ApprovalRequest};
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

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0544_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_cfg(default_ws: PathBuf, extra_ws: Vec<String>) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: default_ws,
        extra_workspaces: extra_ws,
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "ag/gemini-4-neon-high".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ag/gemini-4-neon-high".into(),
            label: "neon-high".into(),
        }],
    }
}

struct TwoStepApprovalExecutor;

#[async_trait]
impl WebChatExecutor for TwoStepApprovalExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: "sess-appr".into(),
            })
            .await;

        // Permintaan izin #1
        let (tx1, rx1) = oneshot::channel();
        let _ = approvals
            .send(ApprovalRequest {
                title: "shell".into(),
                detail: "ls -la".into(),
                reply: tx1,
            })
            .await;
        let ok1 = rx1.await.unwrap_or(false);

        // Permintaan izin #2
        let (tx2, rx2) = oneshot::channel();
        let _ = approvals
            .send(ApprovalRequest {
                title: "write_file".into(),
                detail: "notes.txt".into(),
                reply: tx2,
            })
            .await;
        let ok2 = rx2.await.unwrap_or(false);

        let summary = format!("step1={ok1};step2={ok2}");
        let _ = events
            .send(WebStreamEvent::Delta {
                text: summary.clone(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: "sess-appr".into(),
                final_text: summary,
            })
            .await;
    }
}

#[tokio::test]
async fn sessions_list_returns_workspace_and_all_counts_from_sqlite() {
    let root = temp_dir("sessions");
    let ws1 = root.join("proj-a");
    let ws2 = root.join("proj-b");
    let ws_other = root.join("proj-other");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();
    std::fs::create_dir_all(&ws_other).unwrap();

    let ws1_canon = normalize_sandbox_path(&ws1).to_string_lossy().to_string();
    let ws2_canon = normalize_sandbox_path(&ws2).to_string_lossy().to_string();
    let ws_other_canon = normalize_sandbox_path(&ws_other)
        .to_string_lossy()
        .to_string();

    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let s1 = store
        .create_session(&ws1_canon, "router", "ag/gemini-4-neon-high", "Sesi A1")
        .unwrap();
    store
        .save_message(&s1, &Message::text(Role::User, "halo a1"))
        .unwrap();
    store
        .save_message(&s1, &Message::text(Role::Assistant, "siap a1"))
        .unwrap();

    // Simpan sesi A2 dengan trailing slash untuk menguji canonical matching Termux
    let ws1_slash = format!("{ws1_canon}/");
    let _s2 = store
        .create_session(&ws1_slash, "router", "ag/gemini-4-neon-high", "Sesi A2")
        .unwrap();

    let s3 = store
        .create_session(&ws2_canon, "router", "ag/gemini-4-neon-high", "Sesi B1")
        .unwrap();
    store
        .save_message(&s3, &Message::text(Role::User, "halo b1"))
        .unwrap();

    let _s4 = store
        .create_session(
            &ws_other_canon,
            "router",
            "ag/gemini-4-neon-high",
            "Sesi Luar",
        )
        .unwrap();

    let handle = start_web_server(
        make_cfg(ws1.clone(), vec![ws2.to_string_lossy().to_string()]),
        Arc::clone(&store),
        Arc::new(TwoStepApprovalExecutor),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. /api/status wajib melaporkan jumlah total & sandbox yang nyata (bukan 0!)
    let st: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["sqliteSessionCount"], 4);
    assert_eq!(st["sandboxSessionCount"], 2);

    // 2. /api/sessions?scope=sandbox&workspace=ws1 -> 2 sesi (termasuk yang ada trailing slash)
    let r_ws1: Value = client
        .get(format!("{base}/api/sessions"))
        .query(&[("scope", "sandbox"), ("workspace", ws1_canon.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ws1_sessions = r_ws1["sessions"].as_array().unwrap();
    assert_eq!(ws1_sessions.len(), 2);
    assert_eq!(r_ws1["counts"]["total"], 4);
    assert_eq!(r_ws1["counts"]["sandbox"], 2);
    let found_s1 = ws1_sessions
        .iter()
        .find(|s| s["id"].as_str() == Some(s1.as_str()))
        .expect("Sesi A1 wajib muncul");
    assert_eq!(found_s1["messageCount"], 2);

    // 3. /api/sessions?scope=all&workspace=ws2 -> 4 sesi total, tapi counts.sandbox = 1 (mengikuti ws2)
    let r_all: Value = client
        .get(format!("{base}/api/sessions"))
        .query(&[("scope", "all"), ("workspace", ws2_canon.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_all["sessions"].as_array().unwrap().len(), 4);
    assert_eq!(r_all["counts"]["total"], 4);
    assert_eq!(r_all["counts"]["sandbox"], 1);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn approve_endpoint_accepts_sveltekit_body_without_approval_id_and_supports_approve_all() {
    let root = temp_dir("approve");
    let ws = root.join("sandbox");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());

    let handle = start_web_server(
        make_cfg(ws.clone(), vec![]),
        Arc::clone(&store),
        Arc::new(TwoStepApprovalExecutor),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // Skenario A: step 1 kirim {"decision":"approve"} TANPA approvalId, step 2 kirim {"decision":"deny"} TANPA approvalId
    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "uji approval tanpa id",
            "cwd": ws.to_string_lossy(),
            "approvalMode": "interactive"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut prompt_idx = 0usize;
    let mut resolved_events = 0usize;
    let mut final_text = String::new();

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
                        prompt_idx += 1;
                        let run_id = ev["runId"].as_str().unwrap().to_string();
                        let decision = if prompt_idx == 1 { "approve" } else { "deny" };
                        let c2 = client.clone();
                        let b2 = base.clone();
                        tokio::spawn(async move {
                            // Persis payload SvelteKit ApprovalDialog.svelte: HANYA {"decision": ...}
                            let r = c2
                                .post(format!("{b2}/api/runs/{run_id}/approve"))
                                .json(&json!({"decision": decision}))
                                .send()
                                .await
                                .unwrap();
                            assert_eq!(r.status().as_u16(), 200);
                            let body: Value = r.json().await.unwrap();
                            assert_eq!(body["ok"], true);
                            assert_eq!(body["approved"], decision == "approve");
                        });
                    }
                    "approval_resolved" => {
                        resolved_events += 1;
                    }
                    "done" => {
                        final_text = ev["text"].as_str().unwrap_or("").to_string();
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(prompt_idx, 2);
    assert!(resolved_events >= 1, "event approval_resolved wajib dipancarkan");
    assert_eq!(final_text, "step1=true;step2=false");

    // Skenario B: step 1 kirim {"decision":"approve_all"} TANPA approvalId -> step 2 otomatis disetujui tanpa modal kedua!
    let resp_b = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "uji approve_all",
            "cwd": ws.to_string_lossy(),
            "approvalMode": "interactive"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_b.status().as_u16(), 200);

    let mut stream_b = resp_b.bytes_stream();
    let mut buf_b = String::new();
    let mut prompt_b = 0usize;
    let mut final_b = String::new();

    while let Some(chunk) = stream_b.next().await {
        let bytes = chunk.unwrap();
        buf_b.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf_b.find("\n\n") {
            let frame = buf_b[..pos].to_string();
            buf_b = buf_b[pos + 2..].to_string();
            if let Some(json_str) = frame.lines().find_map(|l| l.strip_prefix("data: ")) {
                let ev: Value = serde_json::from_str(json_str).unwrap();
                match ev["type"].as_str().unwrap_or("") {
                    "approval_required" => {
                        prompt_b += 1;
                        let run_id = ev["runId"].as_str().unwrap().to_string();
                        let c2 = client.clone();
                        let b2 = base.clone();
                        tokio::spawn(async move {
                            let r = c2
                                .post(format!("{b2}/api/runs/{run_id}/approve"))
                                .json(&json!({"decision": "approve_all"}))
                                .send()
                                .await
                                .unwrap();
                            assert_eq!(r.status().as_u16(), 200);
                        });
                    }
                    "done" => {
                        final_b = ev["text"].as_str().unwrap_or("").to_string();
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(prompt_b, 1, "approve_all harus melewati modal izin kedua");
    assert_eq!(final_b, "step1=true;step2=true");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0544() {
    let dir = temp_dir("lean");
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
