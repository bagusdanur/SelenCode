//! Uji regresi & penerimaan v0.5.62 — Live Todo Panel Web UI + Interactive `ask_user` Web UI + `/todo`:
//! 1. `GET /api/sessions/:id` menghidrasi `session.plan[]` langsung dari riwayat `update_plan` di SQLite (0 token LLM).
//! 2. SSE `event: plan` mengirim progres checklist terstruktur secara live dari `WebStreamEvent::Plan`.
//! 3. `ask_user` interaktif penuh di Web UI (`WebChatRequest::ask_tx` -> SSE `event: ask_user_required` ->
//!    `POST /api/runs/:runId/ask` -> `AskUserAnswer` kembali ke agent -> SSE `event: ask_user_resolved`).
//! 4. `/plan` tetap murni toggle Plan Mode (`togglePlan: true`), sedangkan `/todo` tersedia nol-token lintas permukaan.
//! 5. Bundel `assets/webui-spa.bin` memuat `live-plan-panel` & `ask-user-card` sebagai SPA statis murni.
//! 6. Prompt awal tetap `< 2.000` token (0 pemborosan token tambahan).

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Block, Message, Role};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::ask::AskUserRequest;
use selencode::tools::plan::PlanStep;
use selencode::tools::toolsets::{active_tool_specs_for_turn, select_initial_toolsets};
use selencode::tools::default_registry;
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0562_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct PlanAndAskExecutor;

#[async_trait]
impl WebChatExecutor for PlanAndAskExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let sid = req
            .session_id
            .clone()
            .unwrap_or_else(|| "sess-v0562".to_string());
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;

        let _ = events
            .send(WebStreamEvent::Plan {
                steps: vec![
                    PlanStep {
                        text: "Inspeksi proyek".into(),
                        status: "done".into(),
                    },
                    PlanStep {
                        text: "Pilih strategi deploy".into(),
                        status: "in_progress".into(),
                    },
                ],
            })
            .await;

        let chosen = if let Some(ask_tx) = req.ask_tx {
            let (rtx, rrx) = oneshot::channel();
            let _ = ask_tx
                .send(AskUserRequest {
                    question: "Pilih mode build?".into(),
                    choices: vec!["SPA Statis".into(), "Docker".into()],
                    context: Some("Menentukan target bundling".into()),
                    timeout_secs: 60,
                    reply: rtx,
                })
                .await;
            match tokio::time::timeout(std::time::Duration::from_secs(10), rrx).await {
                Ok(Ok(ans)) => ans.response,
                _ => "timeout".into(),
            }
        } else {
            "no-ask-tx".into()
        };

        let _ = events
            .send(WebStreamEvent::Plan {
                steps: vec![
                    PlanStep {
                        text: "Inspeksi proyek".into(),
                        status: "done".into(),
                    },
                    PlanStep {
                        text: "Pilih strategi deploy".into(),
                        status: "done".into(),
                    },
                ],
            })
            .await;

        let final_txt = format!("Pilihan pengguna diterima: {chosen}");
        let _ = events
            .send(WebStreamEvent::Delta {
                text: final_txt.clone(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: sid,
                final_text: final_txt,
            })
            .await;
    }
}

#[tokio::test]
async fn v0562_web_session_plan_hydration_live_sse_plan_and_interactive_ask_user() {
    let dir = temp_dir("web-plan-ask");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "mock-v0562", "Todo & Ask")
        .unwrap();

    // Simpan riwayat panggilan `update_plan` ke SQLite
    store
        .save_message(
            &sid,
            &Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse {
                    id: "up1".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Buat modul backend", "status": "done"},
                            {"text": "Tambah panel todo Web UI", "status": "in_progress"},
                            {"text": "Verifikasi CI & deploy", "status": "pending"}
                        ]
                    }),
                }],
            },
        )
        .unwrap();

    let cfg = WebServerConfig {
        bind_addr: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        default_workspace: dir.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "mock-v0562".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "mock-v0562".into(),
            label: "mock-v0562".into(),
        }],
    };
    let handle = start_web_server(cfg, store.clone(), Arc::new(PlanAndAskExecutor))
        .await
        .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. GET /api/sessions/:id wajib menghidrasi `session.plan[]` dari SQLite (0 LLM call)
    let detail: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let plan_arr = detail["session"]["plan"]
        .as_array()
        .expect("session.plan wajib berupa array");
    assert_eq!(plan_arr.len(), 3);
    assert_eq!(plan_arr[0]["status"], "done");
    assert_eq!(plan_arr[1]["status"], "in_progress");
    assert_eq!(plan_arr[2]["status"], "pending");

    // 2. `/plan` wajib tetap murni toggle Plan Mode (`togglePlan: true`), sedangkan `/todo` menampilkan checklist!
    let plan_resp: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/plan", "sessionId": sid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plan_resp["togglePlan"], true);

    let todo_resp: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/todo", "sessionId": sid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(todo_resp["ok"], true);
    assert_eq!(todo_resp["done"], 1);
    assert_eq!(todo_resp["total"], 3);
    assert!(todo_resp["reply"]
        .as_str()
        .unwrap_or("")
        .contains("Tambah panel todo Web UI"));

    // 3. Jalankan chat streaming -> terima `event: plan` & `event: ask_user_required` -> balas via POST /api/runs/:id/ask!
    let chat_resp = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "Lanjutkan deploy",
            "sessionId": sid,
            "cwd": dir.to_string_lossy()
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), 200);

    let mut stream = chat_resp;
    let mut sse_buf = String::new();
    let mut answered = false;
    let mut saw_plan_event = false;
    let mut saw_ask_event = false;
    let mut saw_ask_resolved = false;
    let mut saw_final_answer = false;

    while let Ok(Some(chunk)) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.chunk(),
    )
    .await
    {
        let Ok(bytes) = chunk else { break };
        sse_buf.push_str(&String::from_utf8_lossy(&bytes));

        while let Some(sep) = sse_buf.find("\n\n") {
            let block = sse_buf[..sep].to_string();
            sse_buf = sse_buf[sep + 2..].to_string();
            let mut ev_name = String::new();
            let mut ev_data = String::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    ev_name = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    ev_data.push_str(rest.trim());
                }
            }
            if ev_data.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&ev_data) else {
                continue;
            };
            if ev_name == "plan" {
                saw_plan_event = true;
            } else if ev_name == "ask_user_required" && !answered {
                saw_ask_event = true;
                let rid = v["runId"].as_str().unwrap().to_string();
                let aid = v["ask"]["id"].as_str().unwrap().to_string();
                assert_eq!(v["ask"]["question"], "Pilih mode build?");
                let ans_res = client
                    .post(format!("{base}/api/runs/{rid}/ask"))
                    .json(&json!({"askId": aid, "response": "SPA Statis"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(ans_res.status(), 200);
                answered = true;
            } else if ev_name == "ask_user_resolved" {
                saw_ask_resolved = true;
            } else if ev_name == "done" {
                if v["finalText"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Pilihan pengguna diterima: SPA Statis")
                {
                    saw_final_answer = true;
                }
            }
        }
        if saw_final_answer {
            break;
        }
    }

    assert!(saw_plan_event, "SSE wajib mengirim event: plan");
    assert!(saw_ask_event, "SSE wajib mengirim event: ask_user_required");
    assert!(saw_ask_resolved, "SSE wajib mengirim event: ask_user_resolved");
    assert!(
        saw_final_answer,
        "agent wajib menerima jawaban ask_user 'SPA Statis' dari Web UI"
    );

    handle.shutdown().await;
}

#[test]
fn v0562_slash_todo_embedded_spa_ui_and_lean_token_budget() {
    assert_eq!(parse_slash_command("/todo"), Some(SlashCommand::Todo));
    assert_eq!(parse_slash_command("/plan"), Some(SlashCommand::Plan));

    // Pastikan bundel SPA tertanam memuat markup Live Todo Panel & kartu ask_user
    let all_assets: String = ui_assets::embedded_paths()
        .into_iter()
        .filter(|p| p.ends_with(".js") || p.ends_with(".css") || p.ends_with(".html"))
        .filter_map(|p| ui_assets::lookup_embedded(&p))
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_assets.contains("live-plan-panel") && all_assets.contains("ask-user-card"),
        "bundel SPA tertanam wajib memuat kelas live-plan-panel dan ask-user-card"
    );

    // Prompt awal sesi baru tetap < 2.000 token (0 pemborosan token tambahan!)
    let dir = temp_dir("lean-budget");
    let reg = default_registry();
    let active = select_initial_toolsets(
        "buat file hello.txt berisi Halo",
        &dir,
        false,
        TurnMode::Execute,
    );
    let specs = active_tool_specs_for_turn(&reg, &active, &HashSet::new(), TurnMode::Execute, false);
    let sys = build_system_prompt(&dir, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo"),
    ];
    let bd = analyze_token_breakdown(&msgs, &specs, reg.names().len());
    assert!(
        bd.total_tokens() < 2_000,
        "prompt awal wajib tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );
}
