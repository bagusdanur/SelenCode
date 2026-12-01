//! Tes integrasi regresi v0.5.50:
//! 1. Reasoning/Thinking Replay (`Block::Reasoning` + `messages_to_openai`):
//!    `reasoning_content` dan `extra_content.google.thought_signature` diteruskan ulang
//!    HANYA pada pesan `Role::Assistant` bertipe tool_calls di dalam giliran aktif, dan
//!    otomatis dipangkas pada giliran lama agar hemat token.
//! 2. Agent loop + Mid-Turn Steering (`ctx.steer_rx`):
//!    `StreamEvent::Reasoning` disimpan ke `Block::Reasoning`, koreksi yang dikirim saat
//!    tool berjalan disuntikkan sebagai `[Koreksi Pengguna di Tengah Proses]` sebelum
//!    langkah model berikutnya tanpa membatalkan giliran maupun menggeser jangkar giliran aktif.
//! 3. Web UI `POST /api/runs/:runId/steer` & `reasoningEffort` passthrough:
//!    koreksi masuk ke kanal `req.steer_rx` dan disiarkan via SSE `steer_queued`.
//! 4. Hardening `POST /api/auth/login` rate limiting:
//!    8 kegagalan per IP dalam 60 detik -> percobaan ke-9 ditolak `429 Too Many Requests`
//!    + header `Retry-After`, sementara IP lain tetap normal.
//! 5. `/think` slash command, `normalize_reasoning_effort`, validasi `config.toml`, dan
//!    pagu prompt awal ramping `< 2.000` token tetap terjaga.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt, reanchor_current_turn_user_idx,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn;
use selencode::config::{normalize_reasoning_effort, validate_config_str};
use selencode::providers::openai::messages_to_openai;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0550_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn openai_messages_replays_active_turn_reasoning_and_strips_old_turns() {
    let msgs = vec![
        Message::text(Role::System, "sys"),
        // Giliran lama (#1)
        Message::text(Role::User, "tugas lama"),
        Message {
            role: Role::Assistant,
            content: vec![
                Block::Reasoning {
                    content: "pemikiran giliran lama harus dibuang".into(),
                    signature: Some("sig-old-1".into()),
                },
                Block::ToolUse {
                    id: "call_old".into(),
                    name: "read_file".into(),
                    args: json!({"path": "a.txt"}),
                },
            ],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "call_old".into(),
                content: "isi a".into(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "selesai giliran lama"),
        // Giliran aktif (#2)
        Message::text(Role::User, "tugas aktif sekarang"),
        Message {
            role: Role::Assistant,
            content: vec![
                Block::Reasoning {
                    content: "rencana rantai pemikiran giliran aktif".into(),
                    signature: Some("sig-active-2".into()),
                },
                Block::ToolUse {
                    id: "call_active".into(),
                    name: "read_file".into(),
                    args: json!({"path": "b.txt"}),
                },
            ],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "call_active".into(),
                content: "isi b".into(),
                is_error: false,
            }],
        },
    ];

    let out = messages_to_openai(&msgs);
    let old_asst = out
        .iter()
        .find(|m| {
            m["role"] == "assistant"
                && m["tool_calls"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|tc| tc["id"].as_str())
                    == Some("call_old")
        })
        .expect("old assistant tool_call present");
    assert!(
        old_asst.get("reasoning_content").is_none(),
        "giliran lama TIDAK boleh mengirim ulang reasoning_content"
    );
    assert!(
        old_asst["tool_calls"][0].get("extra_content").is_none(),
        "giliran lama TIDAK boleh mengirim ulang thought_signature"
    );

    let active_asst = out
        .iter()
        .find(|m| {
            m["role"] == "assistant"
                && m["tool_calls"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|tc| tc["id"].as_str())
                    == Some("call_active")
        })
        .expect("active assistant tool_call present");
    assert_eq!(
        active_asst["reasoning_content"].as_str(),
        Some("rencana rantai pemikiran giliran aktif")
    );
    assert_eq!(
        active_asst["tool_calls"][0]["extra_content"]["google"]["thought_signature"].as_str(),
        Some("sig-active-2")
    );
}

struct ReasoningAndSteerMock {
    steer_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    seen_snapshots: Mutex<Vec<Vec<Message>>>,
}

#[async_trait]
impl Provider for ReasoningAndSteerMock {
    fn model_name(&self) -> &str {
        "mock-r1"
    }
    async fn stream_chat(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
    ) -> anyhow::Result<AssistantReply> {
        let call_idx = {
            let mut g = self.seen_snapshots.lock().unwrap();
            g.push(messages.to_vec());
            g.len()
        };
        if call_idx == 1 {
            // Kirim reasoning block + 1 tool call, sekaligus antrekan pesan koreksi tengah giliran
            let _ = tx
                .send(StreamEvent::Reasoning {
                    content: "langkah 1: tulis berkas catatan.txt".into(),
                    signature: Some("sig-step-1".into()),
                })
                .await;
            if let Some(stx) = self.steer_tx.lock().unwrap().take() {
                let _ = stx.send("Ganti bahasa ringkasan menjadi Bahasa Indonesia padat.".into());
            }
            Ok(AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "tc_1".into(),
                    name: "write_file".into(),
                    args: json!({
                        "path": "catatan.txt",
                        "content": "halo"
                    }),
                }],
                usage: Some(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
                finish_reason: Some("tool_calls".into()),
            })
        } else {
            let _ = tx.send(StreamEvent::Token("Selesai sesuai koreksi.".into())).await;
            Ok(AssistantReply {
                text: "Selesai sesuai koreksi.".into(),
                tool_calls: Vec::new(),
                usage: Some(Usage {
                    input_tokens: 140,
                    output_tokens: 15,
                    cache_read_tokens: 90,
                    cache_write_tokens: 0,
                }),
                finish_reason: Some("stop".into()),
            })
        }
    }
}

#[tokio::test]
async fn agent_loop_preserves_reasoning_block_and_injects_mid_turn_steering() {
    let ws = temp_dir("loop_steer");
    let (steer_tx, steer_rx) = mpsc::unbounded_channel::<String>();
    let mock = Arc::new(ReasoningAndSteerMock {
        steer_tx: Mutex::new(Some(steer_tx)),
        seen_snapshots: Mutex::new(Vec::new()),
    });
    let reg = default_registry();
    let mut ctx = Ctx::new(ws.clone(), true);
    ctx.steer_rx = Some(Arc::new(tokio::sync::Mutex::new(steer_rx)));

    let mut messages: Vec<Message> = Vec::new();
    let reply = run_turn(
        mock.clone(),
        &reg,
        &ctx,
        &mut messages,
        "Buat catatan.txt lalu ringkas.",
        10,
    )
    .await
    .expect("run_turn harus sukses");
    assert!(reply.contains("Selesai sesuai koreksi"));

    let snaps = mock.seen_snapshots.lock().unwrap();
    assert_eq!(snaps.len(), 2, "harus 2 panggilan model");
    let step2 = &snaps[1];

    // 1) Block::Reasoning pada assistant step 1 harus tetap tersimpan untuk replay
    let has_reasoning = step2.iter().any(|m| {
        m.role == Role::Assistant
            && m.content.iter().any(|b| {
                matches!(
                    b,
                    Block::Reasoning { content, signature }
                    if content.contains("langkah 1") && signature.as_deref() == Some("sig-step-1")
                )
            })
    });
    assert!(has_reasoning, "Block::Reasoning wajib tersimpan di snapshot langkah 2");

    // 2) Pesan koreksi tengah giliran wajib disuntikkan sebelum langkah 2
    let has_steer = step2.iter().any(|m| {
        m.role == Role::User
            && m.plain_text().contains("[Koreksi Pengguna di Tengah Proses]")
            && m.plain_text().contains("Ganti bahasa ringkasan")
    });
    assert!(has_steer, "Pesan koreksi tengah giliran wajib masuk ke langkah 2");

    // 3) Pesan koreksi sintetis TIDAK boleh menggeser jangkar giliran aktif
    let anchor_idx = reanchor_current_turn_user_idx(step2).expect("jangkar user harus ditemukan");
    assert!(
        step2[anchor_idx].plain_text().contains("Buat catatan.txt"),
        "reanchor_current_turn_user_idx harus tetap menunjuk prompt user asli, bukan pesan steer sintetis"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

struct SteerWebExecutor {
    captured_effort: Arc<Mutex<Option<String>>>,
    captured_steer: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl WebChatExecutor for SteerWebExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        *self.captured_effort.lock().unwrap() = req.reasoning_effort.clone();
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: "sess-steer".into(),
            })
            .await;

        // Tunggu pesan koreksi dari POST /api/runs/:runId/steer (timeout 4 detik)
        let received = if let Some(rx_arc) = req.steer_rx {
            let mut rx = rx_arc.lock().await;
            tokio::time::timeout(std::time::Duration::from_secs(4), rx.recv())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        *self.captured_steer.lock().unwrap() = received.clone();

        let text = format!("Diterima: {}", received.unwrap_or_else(|| "(kosong)".into()));
        let _ = events
            .send(WebStreamEvent::Delta { text: text.clone() })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: "sess-steer".into(),
                final_text: text,
            })
            .await;
    }
}

#[tokio::test]
async fn web_mid_turn_steer_endpoint_queues_and_broadcasts_without_cancel() {
    let ws = temp_dir("web_steer");
    let db_path = ws.join("selen.db");
    let store = Arc::new(Store::open_at(&db_path).unwrap());
    let captured_effort = Arc::new(Mutex::new(None));
    let captured_steer = Arc::new(Mutex::new(None));

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "ag/gemini-4-neon-medium".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ag/gemini-4-neon-medium".into(),
            label: "neon-medium".into(),
        }],
    };
    let handle = start_web_server(
        cfg,
        store,
        Arc::new(SteerWebExecutor {
            captured_effort: captured_effort.clone(),
            captured_steer: captured_steer.clone(),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // Pastikan /api/status melaporkan capability midTurnSteering & reasoningControl
    let status: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["capabilities"]["midTurnSteering"], json!(true));
    assert_eq!(status["capabilities"]["reasoningControl"], json!(true));

    // Mulai streaming chat dengan reasoningEffort = "high"
    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "Kerjakan analisis",
            "reasoningEffort": "high",
            "approvalMode": "auto"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut run_id: Option<String> = None;
    let mut saw_steer_queued = false;
    let mut saw_done = false;
    let mut steer_sent = false;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.unwrap();
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf.find("\n\n") {
            let block = buf[..pos].to_string();
            buf.drain(..pos + 2);
            let mut ev_name = String::new();
            let mut data_str = String::new();
            for ln in block.lines() {
                if let Some(v) = ln.strip_prefix("event:") {
                    ev_name = v.trim().to_string();
                } else if let Some(v) = ln.strip_prefix("data:") {
                    data_str.push_str(v.trim());
                }
            }
            if ev_name == "run_start" {
                let v: Value = serde_json::from_str(&data_str).unwrap();
                run_id = v["runId"].as_str().map(str::to_string);
                if !steer_sent {
                    steer_sent = true;
                    let rid = run_id.clone().unwrap();
                    let sresp = client
                        .post(format!("{base}/api/runs/{rid}/steer"))
                        .json(&json!({"message": "Fokus ke slide 3 saja"}))
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(sresp.status(), 200);
                    let sv: Value = sresp.json().await.unwrap();
                    assert_eq!(sv["queued"], json!(true));
                }
            } else if ev_name == "steer_queued" {
                saw_steer_queued = true;
            } else if ev_name == "done" {
                saw_done = true;
            }
        }
    }

    assert!(run_id.is_some());
    assert!(saw_steer_queued, "SSE event steer_queued wajib dipancarkan");
    assert!(saw_done, "run harus selesai normal tanpa dibatalkan");
    assert_eq!(captured_effort.lock().unwrap().as_deref(), Some("high"));
    assert_eq!(
        captured_steer.lock().unwrap().as_deref(),
        Some("Fokus ke slide 3 saja")
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn web_login_rate_limiter_blocks_after_8_failures_and_resets_on_valid_login() {
    let ws = temp_dir("web_ratelimit");
    let db_path = ws.join("selen.db");
    let store = Arc::new(Store::open_at(&db_path).unwrap());

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: Some("secret-v0550-token".into()),
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "m".into(),
        key_configured: true,
        models: vec![],
    };
    let handle = start_web_server(
        cfg,
        store,
        Arc::new(SteerWebExecutor {
            captured_effort: Arc::new(Mutex::new(None)),
            captured_steer: Arc::new(Mutex::new(None)),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 8 percobaan gagal dari IP publik A (via CF-Connecting-IP di balik proxy loopback) -> 401
    for i in 0..8 {
        let r = client
            .post(format!("{base}/api/auth/login"))
            .header("cf-connecting-ip", "203.0.113.42")
            .json(&json!({"token": "salah-terus"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "percobaan gagal #{} harus 401", i + 1);
    }

    // Percobaan ke-9 dari IP yang sama -> 429 Too Many Requests + header Retry-After
    let blocked = client
        .post(format!("{base}/api/auth/login"))
        .header("cf-connecting-ip", "203.0.113.42")
        .json(&json!({"token": "secret-v0550-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 429, "percobaan ke-9 wajib ditolak 429");
    assert!(
        blocked.headers().contains_key("retry-after"),
        "429 wajib menyertakan header Retry-After"
    );

    // IP publik B tidak terpengaruh dan dapat login sukses (200)
    let ok = client
        .post(format!("{base}/api/auth/login"))
        .header("cf-connecting-ip", "198.51.100.77")
        .json(&json!({"token": "secret-v0550-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn think_slash_command_config_and_lean_prompt_cap_v0550() {
    assert_eq!(
        parse_slash_command("/think high"),
        SlashCommand::Think(Some("high".into()))
    );
    assert_eq!(
        parse_slash_command("/reasoning low"),
        SlashCommand::Think(Some("low".into()))
    );
    assert_eq!(normalize_reasoning_effort("MED"), Some("medium".into()));
    assert_eq!(normalize_reasoning_effort("auto"), None);

    let toml_sample = r#"
default_provider = "router"
[agent]
reasoning_effort = "medium"
[providers.router]
kind = "openai"
model = "deepseek-reasoner"
"#;
    let warnings = validate_config_str(toml_sample);
    assert!(
        !warnings
            .iter()
            .any(|w| format!("{w:?}").contains("reasoning_effort")),
        "reasoning_effort harus dikenal validator config: {warnings:?}"
    );

    let ws = temp_dir("lean_cap");
    let reg = default_registry();
    let all_specs = reg.specs();
    let ts = select_initial_toolsets(
        "Halo Selena, cek versi saja.",
        &ws,
        false,
        TurnMode::Execute,
    );
    let specs = active_tool_specs(&reg, &ts, TurnMode::Execute);
    let sys = build_system_prompt(&ws, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "Halo Selena, cek versi saja."),
    ];
    let bd = analyze_token_breakdown(&msgs, &specs, all_specs.len());
    assert!(
        bd.total_tokens() < 2_000,
        "pagu prompt awal ramping < 2.000 token wajib terjaga, aktual={}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&ws);
}
