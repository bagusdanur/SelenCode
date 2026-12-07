//! Tes integrasi regresi v0.5.51:
//! 1. `/fork` & `/rewind` pada SQLite (`Store::fork_session`, `Store::rewind_session`, `rewind_messages`):
//!    fork menyalin pesan + fakta lingkungan secara atomik tanpa menyentuh sesi sumber;
//!    rewind memundurkan `n` giliran user sejati tanpa pernah menghapus `Role::System`.
//! 2. Prompt Cache Boundary (`src/agent/loop.rs` & `src/providers/anthropic.rs`):
//!    penemuan `EnvFact` baru di tengah giliran masuk ke pesan `Role::System` dinamis di
//!    indeks 1 (SETELAH batas cache) sehingga `snapshot[0]` (prefiks statis) tetap 100%
//!    byte-identik dan `apply_prompt_caching` hanya menandai `system[0]` sebagai `ephemeral`.
//! 3. Endpoint Web UI `POST /api/sessions/:id/fork`, `POST /api/sessions/:id/rewind`, serta
//!    Cache TTL Clock (`promptCacheTtlSecs: 300`, `cacheTtlSecs`, `lastCacheTouchAt` pada SSE `done`).
//! 4. Perintah `/rewind` & `/fork` di `parse_slash_command` dan pagar prompt awal `< 2.000` token.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt, rewind_messages, PROMPT_CACHE_TTL_SECS,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_counted;
use selencode::providers::anthropic;
use selencode::providers::{
    AssistantReply, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec,
};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx, Registry, Tool};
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
        "selen_v0551_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn store_fork_and_rewind_preserve_system_and_isolate_source() {
    let ws = temp_dir("store_fork_rewind");
    let store = Store::open_at(&ws.join("selen.db")).unwrap();
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "m", "Sesi Asal")
        .unwrap();

    let seed = vec![
        Message::text(Role::System, "Prompt sistem statis"),
        Message::text(Role::User, "Giliran 1"),
        Message::text(Role::Assistant, "Jawaban 1"),
        Message::text(Role::User, "Giliran 2"),
        Message::text(Role::Assistant, "Jawaban 2"),
        Message::text(Role::User, "Giliran 3"),
        Message::text(Role::Assistant, "Jawaban 3"),
    ];
    store.save_messages(&sid, &seed).unwrap();
    let _ = store.upsert_session_env_fact(&sid, "not_git_repo:/tmp", "bukan repo git");

    // 1. Fork penuh ke cabang baru
    let (fork_id, copied, fork_title) = store
        .fork_session(&sid, None, Some("Eksperimen B"))
        .unwrap();
    assert_ne!(fork_id, sid);
    assert_eq!(copied, 7);
    assert_eq!(fork_title, "Eksperimen B");
    assert_eq!(store.load_messages(&fork_id).unwrap().len(), 7);
    assert!(
        !store.load_session_env_facts(&fork_id).unwrap().is_empty(),
        "env_facts harus ikut tersalin saat fork"
    );

    // 2. Rewind 1 giliran pada cabang -> hanya cabang berubah, sumber tetap 7 pesan!
    let rw = store.rewind_session(&fork_id, 1).unwrap();
    assert_eq!(rw.removed_turns, 1);
    assert_eq!(rw.removed_messages, 2);
    assert_eq!(rw.remaining_turns, 2);
    assert_eq!(rw.remaining_messages, 5);
    assert_eq!(store.load_messages(&fork_id).unwrap().len(), 5);
    assert_eq!(store.load_messages(&fork_id).unwrap()[0].role, Role::System);
    assert_eq!(
        store.load_messages(&sid).unwrap().len(),
        7,
        "sesi sumber tidak boleh berubah saat cabang di-rewind"
    );

    // 3. Fork parsial (hanya simpan 1 giliran pertama)
    let (short_id, short_count, _) = store.fork_session(&sid, Some(1), None).unwrap();
    assert_eq!(short_count, 3); // System + User1 + Asst1
    assert_eq!(store.load_messages(&short_id).unwrap().len(), 3);

    // 4. Unit test rewind_messages melewati pesan user sintetis
    let mut synthetic_msgs = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "pertanyaan asli"),
        Message::text(Role::User, "[Koreksi Pengguna di Tengah Proses]\nubah warna"),
        Message::text(Role::Assistant, "siap"),
    ];
    let r2 = rewind_messages(&mut synthetic_msgs, 1);
    assert_eq!(r2.removed_turns, 1);
    assert_eq!(synthetic_msgs.len(), 1);
    assert_eq!(synthetic_msgs[0].role, Role::System);

    let _ = std::fs::remove_dir_all(&ws);
}

struct FakeNonGitShell;

#[async_trait]
impl Tool for FakeNonGitShell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_shell".into(),
            description: "shell palsu".into(),
            parameters: json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            }),
        }
    }
    async fn run(&self, _args: Value, _ctx: &Ctx) -> anyhow::Result<String> {
        Ok("exit code: 128\nfatal: not a git repository (or any of the parent directories): .git".into())
    }
}

#[tokio::test]
async fn prompt_cache_boundary_keeps_static_system_prefix_byte_identical_across_env_facts() {
    let ws = temp_dir("cache_boundary");
    let captured_sys_msgs: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));

    struct BoundaryProv {
        calls: AtomicUsize,
        captured: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl Provider for BoundaryProv {
        fn model_name(&self) -> &str {
            "mock-cache-v0551"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let sys_list: Vec<String> = msgs
                .iter()
                .filter(|m| {
                    m.role == Role::System
                        || m.plain_text().contains("[RUNTIME_CONTEXT")
                })
                .map(|m| m.plain_text())
                .collect();
            self.captured.lock().unwrap().push(sys_list);

            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "sh_1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "git status"}),
                    }],
                    usage: None,
                    finish_reason: Some("tool_calls".into()),
                })
            } else {
                Ok(AssistantReply {
                    text: "Bukan repo git, selesai.".into(),
                    tool_calls: Vec::new(),
                    usage: None,
                    finish_reason: Some("stop".into()),
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(BoundaryProv {
        calls: AtomicUsize::new(0),
        captured: captured_sys_msgs.clone(),
    });
    let reg = Registry::new().register(Arc::new(FakeNonGitShell));
    let ctx = Ctx::new(ws.clone(), true);
    let mut msgs = Vec::new();
    let _ = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Periksa kondisi repositori dan jalankan pemeriksaan berkas",
        5,
    )
    .await
    .unwrap();

    let snaps = captured_sys_msgs.lock().unwrap();
    assert_eq!(snaps.len(), 2);
    assert_eq!(
        snaps[0][0], snaps[1][0],
        "prefiks statis snapshot[0] WAJIB 100% byte-identik walau EnvFact baru ditemukan di tengah giliran!"
    );
    assert!(
        snaps[1].len() >= 2 && snaps[1][1].contains("Fakta Lingkungan Sesi Terverifikasi"),
        "EnvFact dinamis wajib diletakkan di pesan Role::System terpisah (indeks 1, setelah batas cache): {:?}",
        snaps[1]
    );

    // Uji Anthropic Prompt Cache Boundary: blok[0] ephemeral, blok[1] dinamis tanpa cache_control
    let anth_msgs = vec![
        Message::text(Role::System, snaps[1][0].clone()),
        Message::text(Role::System, snaps[1][1].clone()),
        Message::text(Role::User, "halo"),
    ];
    let mut body = anthropic::build_request(&anth_msgs, &[], "claude-sonnet", 1024);
    anthropic::apply_prompt_caching(&mut body);
    let sys_arr = body["system"].as_array().expect("system harus array 2 blok");
    assert_eq!(sys_arr.len(), 2);
    assert_eq!(sys_arr[0]["cache_control"]["type"], "ephemeral");
    assert!(
        sys_arr[1].get("cache_control").is_none(),
        "blok dinamis setelah boundary tidak boleh diberi cache_control"
    );
    assert!(body.to_string().matches("\"cache_control\"").count() <= 4);

    let _ = std::fs::remove_dir_all(&ws);
}

struct EchoExecutor;

#[async_trait]
impl WebChatExecutor for EchoExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let sid = req.session_id.unwrap_or_else(|| "sess-ttl".into());
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: sid,
                final_text: "ok".into(),
            })
            .await;
    }
}

#[tokio::test]
async fn web_session_fork_and_rewind_endpoints_and_cache_ttl_clock() {
    let ws = temp_dir("web_fork_rewind");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "m", "Sesi Web")
        .unwrap();
    store
        .save_messages(
            &sid,
            &[
                Message::text(Role::System, "sys"),
                Message::text(Role::User, "u1"),
                Message::text(Role::Assistant, "a1"),
                Message::text(Role::User, "u2"),
                Message::text(Role::Assistant, "a2"),
            ],
        )
        .unwrap();

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "m".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "m".into(),
            label: "m".into(),
        }],
    };
    let handle = start_web_server(cfg, store.clone(), Arc::new(EchoExecutor))
        .await
        .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. /api/status melaporkan capability sessionFork, sessionRewind, cacheTtlClock, promptCacheTtlSecs
    let status: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["promptCacheTtlSecs"], json!(PROMPT_CACHE_TTL_SECS));
    assert_eq!(status["capabilities"]["sessionFork"], json!(true));
    assert_eq!(status["capabilities"]["sessionRewind"], json!(true));
    assert_eq!(status["capabilities"]["cacheTtlClock"], json!(true));

    // 2. POST /api/sessions/:id/fork
    let fork_res: Value = client
        .post(format!("{base}/api/sessions/{sid}/fork"))
        .json(&json!({"title": "Cabang Web"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork_res["ok"], json!(true));
    let fork_id = fork_res["sessionId"].as_str().unwrap().to_string();
    assert_ne!(fork_id, sid);
    assert_eq!(fork_res["messageCount"], json!(5));

    // 3. POST /api/sessions/:id/rewind pada cabang
    let rw_res: Value = client
        .post(format!("{base}/api/sessions/{fork_id}/rewind"))
        .json(&json!({"turns": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rw_res["ok"], json!(true));
    assert_eq!(rw_res["removedTurns"], json!(1));
    assert_eq!(rw_res["remainingTurns"], json!(1));
    assert_eq!(store.load_messages(&sid).unwrap().len(), 5);
    assert_eq!(store.load_messages(&fork_id).unwrap().len(), 3);

    // 4. SSE done menyertakan cacheTtlSecs & lastCacheTouchAt
    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({"message": "tes ttl", "sessionId": sid, "approvalMode": "auto"}))
        .send()
        .await
        .unwrap();
    let mut stream = resp.bytes_stream();
    let mut raw = String::new();
    while let Some(c) = stream.next().await {
        raw.push_str(&String::from_utf8_lossy(&c.unwrap()));
    }
    assert!(raw.contains("\"cacheTtlSecs\":300"), "SSE done wajib menyertakan cacheTtlSecs: {raw}");
    assert!(raw.contains("\"lastCacheTouchAt\""), "SSE done wajib menyertakan lastCacheTouchAt");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn slash_commands_rewind_fork_and_lean_prompt_cap_v0551() {
    assert_eq!(
        parse_slash_command("/rewind 2"),
        SlashCommand::Rewind(Some("2".into()))
    );
    assert_eq!(parse_slash_command("/rewind"), SlashCommand::Rewind(None));
    assert_eq!(
        parse_slash_command("/fork eksperimen baru"),
        SlashCommand::Fork(Some("eksperimen baru".into()))
    );

    let ws = temp_dir("lean_v0551");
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
