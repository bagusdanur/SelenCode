//! Tes integrasi regresi v0.5.53 (berdasarkan audit forensik `selen-termux.db`):
//! 1. Lantai `max_output_tokens = 32_768` di `effective_openai_max_output_tokens` kini mencakup
//!    model reasoning OpenRouter/DeepSeek/StepFun/Qwen/Kimi (`oc/deepseek-v4.1-flash-free`,
//!    `nous/stepfun/step-3.7-flash:free`, dll.) agar tidak terpotong di 8192.
//! 2. Auto-recovery 1x untuk `finish_reason=length` / tool call terpotong `_raw` di `agent/loop.rs`:
//!    model langsung diarahkan memecah jadi modul kecil di dalam giliran yang sama tanpa memutus sesi.
//! 3. Filter probe lingkungan di `is_verification_shell_cmd` (`for ... command -v ...`, `python3 -c "import pptx"`):
//!    tidak lagi memicu false-positive `[Status Verifikasi Akhir — BELUM TERVERIFIKASI]`.
//! 4. Endpoint slash command Web UI `POST /api/command` (`/help`, `/think`, `/rewind`, `/fork`,
//!    `/model`, `/usage`, `/status`) bekerja instan (0 token LLM) + rekonstruksi kartu `files`
//!    persisten pada `GET /api/sessions/:id`.

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::corrector::is_verification_shell_cmd;
use selencode::agent::plan::TurnMode;
use selencode::agent::{run_turn_counted, OUTPUT_TRUNCATION_HEADER};
use selencode::providers::openai::effective_openai_max_output_tokens;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0553_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn reasoning_models_get_32k_output_floor_including_deepseek_and_stepfun() {
    assert_eq!(
        effective_openai_max_output_tokens("oc/deepseek-v4.1-flash-free", 8192),
        32_768
    );
    assert_eq!(
        effective_openai_max_output_tokens("nous/stepfun/step-3.7-flash:free", 8192),
        32_768
    );
    assert_eq!(
        effective_openai_max_output_tokens("deepseek-reasoner", 16_384),
        32_768
    );
    assert_eq!(
        effective_openai_max_output_tokens("qwen/qwen3-235b-a22b", 8192),
        32_768
    );
    assert_eq!(
        effective_openai_max_output_tokens("ag/gemini-4-neon-medium", 16_384),
        32_768
    );
    // Model 16k biasa seperti gpt-4o tetap aman pada nilai konfigurasinya
    assert_eq!(effective_openai_max_output_tokens("gpt-4o", 8192), 8192);
}

#[tokio::test]
async fn length_truncation_auto_recovers_once_without_aborting_turn() {
    let ws = temp_dir("len_recover");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "oc/deepseek-v4.1-flash-free", "uji")
        .unwrap();
    let saw_nudge = Arc::new(Mutex::new(false));

    struct LengthRecoverProv {
        calls: AtomicUsize,
        saw_nudge: Arc<Mutex<bool>>,
    }

    #[async_trait]
    impl Provider for LengthRecoverProv {
        fn model_name(&self) -> &str {
            "oc/deepseek-v4.1-flash-free"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Percobaan 1: terpotong length dengan argumen JSON `_raw`
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c_trunc".into(),
                        name: "write_file".into(),
                        args: json!({"_raw": "{\"path\":\"big.js\",\"content\":\"const x = 1;..."}),
                    }],
                    finish_reason: Some("length".into()),
                    usage: Some(Usage {
                        input_tokens: 4_000,
                        output_tokens: 8_192,
                        ..Default::default()
                    }),
                })
            } else if n == 1 {
                // Percobaan 2 (auto-retry): harus menerima nudge pemecahan modul!
                let has_nudge = msgs
                    .iter()
                    .any(|m| m.plain_text().contains("Terpotong Batas Token Keluaran"));
                *self.saw_nudge.lock().unwrap() = has_nudge;
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c_ok".into(),
                        name: "write_file".into(),
                        args: json!({"path": "part1.js", "content": "export const ok = true;\n"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 4_100,
                        output_tokens: 120,
                        ..Default::default()
                    }),
                })
            } else {
                Ok(AssistantReply {
                    text: "Berhasil dipecah ke part1.js tanpa terpotong.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 4_250,
                        output_tokens: 30,
                        ..Default::default()
                    }),
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(LengthRecoverProv {
        calls: AtomicUsize::new(0),
        saw_nudge: saw_nudge.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs = Vec::new();
    let (out, _usage) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Buat modul part1.js", 6)
        .await
        .unwrap();

    assert!(*saw_nudge.lock().unwrap(), "retry length wajib mengirim nudge pemecahan modul");
    assert!(ws.join("part1.js").is_file(), "berkas kecil hasil recovery wajib terbuat");
    assert!(!ws.join("big.js").exists(), "tool call terpotong tidak boleh tereksekusi");
    assert!(
        !out.contains(OUTPUT_TRUNCATION_HEADER),
        "giliran yang pulih otomatis tidak boleh menampilkan pesan error terpotong: {out}"
    );
    assert!(out.contains("Berhasil dipecah"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn corrector_ignores_env_probe_commands_like_command_v_and_python_import() {
    assert!(
        !is_verification_shell_cmd(&json!({
            "command": "for c in node npm python python3 pip pip3; do printf \"%s: \" \"$c\"; command -v \"$c\" || echo MISSING; done"
        })),
        "loop probe `command -v` bukan perintah verifikasi proyek"
    );
    assert!(
        !is_verification_shell_cmd(&json!({
            "command": "python3 -c \"import pptx; print(pptx.__version__)\""
        })),
        "probe `python3 -c import` bukan perintah tes proyek"
    );
    assert!(
        is_verification_shell_cmd(&json!({
            "command": "python3 -c \"assert 2 + 2 == 4\""
        })),
        "skrip `python3 -c assert` tetap harus dikenali sebagai verifikasi"
    );
    assert!(is_verification_shell_cmd(&json!({ "command": "pytest -q" })));
}

struct NoopExecutor;

#[async_trait]
impl WebChatExecutor for NoopExecutor {
    async fn run_chat(
        &self,
        _req: WebChatRequest,
        _events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
    }
}

#[tokio::test]
async fn web_slash_command_endpoint_and_persistent_send_file_cards() {
    let ws = temp_dir("web_slash");
    std::fs::write(ws.join("deck.pptx"), b"PK\x03\x04dummy-pptx-bytes").unwrap();
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "m1", "Sesi PPT")
        .unwrap();
    store
        .save_messages(
            &sid,
            &[
                Message::text(Role::System, "sys"),
                Message::text(Role::User, "Kirim deck.pptx"),
                Message {
                    role: Role::Assistant,
                    content: vec![Block::ToolUse {
                        id: "sf_1".into(),
                        name: "send_file".into(),
                        args: json!({"path": "deck.pptx", "caption": "Slide Presentasi"}),
                    }],
                },
                Message {
                    role: Role::Tool,
                    content: vec![Block::ToolResult {
                        id: "sf_1".into(),
                        content: "OK: deck.pptx disiapkan".into(),
                        is_error: false,
                    }],
                },
                Message::text(Role::Assistant, "Sudah kukirim deck.pptx."),
            ],
        )
        .unwrap();
    let _ = store.record_usage(&sid, "m1", 5_000, 300);

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "m1".into(),
        key_configured: true,
        models: vec![
            WebModelOption { id: "m1".into(), label: "m1".into() },
            WebModelOption { id: "m2".into(), label: "m2".into() },
        ],
    };
    let handle = start_web_server(cfg, store.clone(), Arc::new(NoopExecutor))
        .await
        .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. /api/status melaporkan capability slashCommands
    let st: Value = client.get(format!("{base}/api/status")).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["capabilities"]["slashCommands"], json!(true));

    // 2. GET /api/sessions/:id merekonstruksi kartu download `files` persisten pasca-refresh!
    let detail: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msgs = detail["session"]["messages"].as_array().unwrap();
    let asst = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
    let files = asst["files"].as_array().expect("kartu file send_file wajib persisten saat sesi dibuka ulang");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], json!("deck.pptx"));

    // 3. POST /api/command: /help, /think high, /usage, /status, /model 2, /fork, /rewind
    let r_help: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/help"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_help["ok"], json!(true));
    assert!(r_help["reply"].as_str().unwrap().contains("/think"));

    let r_think: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/think high"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_think["reasoningEffort"], json!("high"));

    let r_usage: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/usage", "sessionId": sid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r_usage["reply"].as_str().unwrap().contains("5000"));

    let r_model: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/model 2"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_model["ok"], json!(true));
    assert_eq!(r_model["syncModels"]["activeModel"], json!("m2"));

    let r_fork: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/fork Cabang Slash", "sessionId": sid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_fork["ok"], json!(true));
    let fork_id = r_fork["switchSessionId"].as_str().unwrap().to_string();
    assert_ne!(fork_id, sid);

    let r_rw: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/rewind 1", "sessionId": fork_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r_rw["ok"], json!(true));
    assert_eq!(r_rw["reloadSession"], json!(true));

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn lean_prompt_cap_unchanged_v0553() {
    let ws = temp_dir("lean_v0553");
    let reg = default_registry();
    let all_specs = reg.specs();
    let ts = select_initial_toolsets("Halo Selena, cek singkat.", &ws, false, TurnMode::Execute);
    let specs = active_tool_specs(&reg, &ts, TurnMode::Execute);
    let sys = build_system_prompt(&ws, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "Halo Selena, cek singkat."),
    ];
    let bd = analyze_token_breakdown(&msgs, &specs, all_specs.len());
    assert!(bd.total_tokens() < 2_000);
    let _ = std::fs::remove_dir_all(&ws);
}
