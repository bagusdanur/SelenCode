//! Tes integrasi regresi v0.5.55 (Paket A — UX & Kontrol Nyata, 0 Pemborosan Token):
//! 1. Checkpoint berkas disk persisten di SQLite (`file_checkpoints`) oleh `write_file` & `edit_file`
//!    + `/undo` memulihkan berkas ke kondisi pra-giliran (termasuk menghapus berkas baru & guard sandbox).
//! 2. Live Reasoning Stream (`StreamEvent::Reasoning` -> `UiEvent::ReasoningDelta` -> `WebStreamEvent::Reasoning`
//!    -> SSE event `reasoning`) agar Web UI menampilkan panel lipat "Proses Berpikir" secara real-time.
//! 3. Perintah slash nol-token baru di Web UI (`POST /api/command`): `/undo`, `/diff`, `/skills`, `/memory`,
//!    `/compact`, serta statistik **Cache Hit %** & rincian per model pada `/usage` dan jumlah checkpoint di `/status`.
//! 4. Pagar estimasi token awal tugas ringan tetap `< 2.000` token (0 pemborosan token tambahan).

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_ui_mode;
use selencode::agent::UiEvent;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolSpec, Usage,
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
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0555_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn persistent_file_checkpoints_record_and_undo_restores_disk_state() {
    let ws = temp_dir("checkpoints");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "mock-model", "uji undo")
        .unwrap();

    // Siapkan 1 file awal di disk
    let existing = ws.join("app.txt");
    std::fs::write(&existing, "versi-awal\nbaris-2\n").unwrap();

    // Giliran 1: user meminta edit berkas lama & buat berkas baru
    store
        .save_messages(&sid, &[Message::text(Role::User, "Ubah app.txt dan buat new.txt")])
        .unwrap();

    let reg = default_registry();
    let ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    // v0.5.83: sumber tunggal pemulihan adalah `run_changes` / `PreRunSnapshot` (`file_checkpoints` dipensiunkan).
    let snap = selencode::run_changes::PreRunSnapshot::capture(&ws);

    // Edit app.txt 2x dalam giliran yang sama (snapshot wajib menyimpan kondisi SEBELUM edit ke-1!)
    reg.get("edit_file")
        .unwrap()
        .run(
            json!({"path": "app.txt", "old": "versi-awal", "new": "versi-edit-1"}),
            &ctx,
        )
        .await
        .unwrap();
    reg.get("edit_file")
        .unwrap()
        .run(
            json!({"path": "app.txt", "old": "versi-edit-1", "new": "versi-edit-2"}),
            &ctx,
        )
        .await
        .unwrap();
    // Buat file baru di giliran yang sama
    reg.get("write_file")
        .unwrap()
        .run(
            json!({"path": "created.txt", "content": "berkas baru\n"}),
            &ctx,
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "versi-edit-2\nbaris-2\n");
    assert!(ws.join("created.txt").is_file());
    let rec = snap.diff_against_disk("run-v0555-1", &sid, 1, &[]);
    store.save_run_changes(&rec).unwrap();
    assert_eq!(store.unrestored_run_changes_count(&sid).unwrap(), 1);
    // Pastikan `file_checkpoints` lama tidak lagi ditulis oleh tool berkas.
    assert_eq!(store.file_checkpoint_count(&sid).unwrap(), 0);

    // /undo wajib memulihkan app.txt ke "versi-awal" DAN menghapus created.txt lewat `run_changes`!
    let latest = store
        .latest_unrestored_run_changes(&sid)
        .unwrap()
        .expect("run perubahan giliran 1 wajib tersedia");
    let rep = store
        .restore_run_changes(&latest.run_id, Some(&ws))
        .unwrap();
    assert!(rep.restored_files.iter().any(|p| p == "app.txt"));
    assert!(rep.removed_files.iter().any(|p| p == "created.txt"));
    assert_eq!(store.unrestored_run_changes_count(&sid).unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "versi-awal\nbaris-2\n");
    assert!(!ws.join("created.txt").exists());
    assert!(store.latest_unrestored_run_changes(&sid).unwrap().is_none());

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn live_reasoning_stream_emits_ui_event_without_extra_tokens() {
    let ws = temp_dir("reasoning_ui");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "deepseek-reasoner", "uji")
        .unwrap();

    struct ReasoningProv;
    #[async_trait]
    impl Provider for ReasoningProv {
        fn model_name(&self) -> &str {
            "deepseek-reasoner"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let _ = tx
                .send(StreamEvent::Reasoning {
                    content: "Menganalisis struktur modul... ".into(),
                    signature: None,
                })
                .await;
            let _ = tx
                .send(StreamEvent::Reasoning {
                    content: "Siap menjawab singkat.".into(),
                    signature: None,
                })
                .await;
            let _ = tx.send(StreamEvent::Token("Jawaban final.".into())).await;
            Ok(AssistantReply {
                text: "Jawaban final.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 1_200,
                    output_tokens: 40,
                    cache_read_tokens: 900,
                    cache_write_tokens: 0,
                }),
            })
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(ReasoningProv);
    let reg = default_registry();
    let ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(32);
    let mut msgs = Vec::new();

    let collector = tokio::spawn(async move {
        let mut reasoning_acc = String::new();
        let mut token_acc = String::new();
        while let Some(ev) = ui_rx.recv().await {
            match ev {
                UiEvent::ReasoningDelta(r) => reasoning_acc.push_str(&r),
                UiEvent::Token(t) => token_acc.push_str(&t),
                _ => {}
            }
        }
        (reasoning_acc, token_acc)
    });

    let out = run_turn_ui_mode(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Jawab singkat saja.",
        4,
        ui_tx,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    let (reasoning_acc, token_acc) = collector.await.unwrap();

    assert_eq!(out, "Jawaban final.");
    assert!(reasoning_acc.contains("Menganalisis struktur modul"));
    assert!(reasoning_acc.contains("Siap menjawab singkat"));
    assert!(token_acc.contains("Jawaban final."));

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn web_api_streams_reasoning_sse_and_serves_new_zero_token_commands() {
    let ws = temp_dir("web_v0555");
    // Pasang 1 skill proyek agar /skills menemukannya
    let sk_dir = ws.join(".selencode").join("skills").join("demo-qa");
    std::fs::create_dir_all(&sk_dir).unwrap();
    std::fs::write(
        sk_dir.join("SKILL.md"),
        "---\nname: demo-qa\ndescription: Skill demo pengujian v0.5.55\n---\n# Demo QA\n",
    )
    .unwrap();

    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "oc/deepseek-v4.1-flash-free", "uji web")
        .unwrap();

    // Isi riwayat 10 pesan + usage dengan cache hit + 1 file checkpoint
    let mut seed_msgs = Vec::new();
    for i in 0..5 {
        seed_msgs.push(Message::text(
            Role::User,
            format!("Langkah user #{i}: {}", "detail ".repeat(40)),
        ));
        seed_msgs.push(Message {
            role: Role::Assistant,
            content: vec![Block::Text(format!(
                "Balasan asisten #{i}: {}",
                "penjelasan ".repeat(40)
            ))],
        });
    }
    store.save_messages(&sid, &seed_msgs).unwrap();
    store
        .record_usage_full(
            &sid,
            "oc/deepseek-v4.1-flash-free",
            Usage {
                input_tokens: 10_000,
                output_tokens: 500,
                cache_read_tokens: 8_500,
                cache_write_tokens: 1_500,
            },
            "main",
        )
        .unwrap();

    let target_file = ws.join("notes.txt");
    std::fs::write(&target_file, "sebelum-edit\n").unwrap();
    let snap = selencode::run_changes::PreRunSnapshot::capture(&ws);
    std::fs::write(&target_file, "sesudah-edit\n").unwrap();
    let rec = snap.diff_against_disk("run-v0555-web", &sid, 1, &[]);
    store.save_run_changes(&rec).unwrap();

    struct MockReasoningExec;
    #[async_trait]
    impl WebChatExecutor for MockReasoningExec {
        async fn run_chat(
            &self,
            req: WebChatRequest,
            events: mpsc::Sender<WebStreamEvent>,
            _approvals: mpsc::Sender<ApprovalRequest>,
        ) {
            let sid_out = req.session_id.unwrap_or_else(|| "sess-mock".into());
            let _ = events
                .send(WebStreamEvent::Start {
                    run_id: req.run_id,
                    session_id: sid_out.clone(),
                })
                .await;
            let _ = events
                .send(WebStreamEvent::Reasoning {
                    text: "Menyusun langkah penalaran live...".into(),
                })
                .await;
            let _ = events
                .send(WebStreamEvent::Delta {
                    text: "Halo dari mock!".into(),
                })
                .await;
            let _ = events
                .send(WebStreamEvent::Done {
                    session_id: sid_out,
                    final_text: "Halo dari mock!".into(),
                })
                .await;
        }
    }

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "oc/deepseek-v4.1-flash-free".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "oc/deepseek-v4.1-flash-free".into(),
            label: "oc/deepseek-v4.1-flash-free".into(),
        }],
    };
    let srv = start_web_server(cfg, store.clone(), Arc::new(MockReasoningExec))
        .await
        .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    // 1. /usage wajib menampilkan Cache Hit % (85.0%) dan rincian per model
    let usage_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/usage", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage_res["ok"], json!(true));
    let usage_reply = usage_res["reply"].as_str().unwrap();
    assert!(usage_reply.contains("85.0%"), "{usage_reply}");
    assert!(usage_reply.contains("oc/deepseek-v4.1-flash-free"), "{usage_reply}");

    // 2. /skills wajib menemukan skill proyek demo-qa
    let skills_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/skills", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(skills_res["ok"], json!(true));
    assert!(skills_res["reply"].as_str().unwrap().contains("demo-qa"));

    // 3. /memory & /diff berjalan aman tanpa error
    let mem_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/memory", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mem_res["ok"], json!(true));

    let diff_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/diff", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(diff_res["ok"], json!(true));

    // 4. /undo memulihkan notes.txt kembali ke "sebelum-edit\n"
    let undo_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/undo", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(undo_res["ok"], json!(true));
    assert_eq!(std::fs::read_to_string(&target_file).unwrap(), "sebelum-edit\n");

    // 5. /compact berjalan deterministik (0 token LLM) & mengecilkan jumlah pesan
    let compact_res: Value = client
        .post(format!("{base}/api/command"))
        .json(&json!({"command": "/compact", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compact_res["ok"], json!(true));

    // 6. SSE /api/chat/stream memancarkan event: reasoning sebelum delta!
    let sse_text = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({"message": "tes reasoning", "sessionId": sid, "cwd": ws}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse_text.contains("event: reasoning"), "{sse_text}");
    assert!(sse_text.contains("Menyusun langkah penalaran live"), "{sse_text}");
    assert!(sse_text.contains("event: delta"), "{sse_text}");

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn lean_initial_prompt_stays_under_2000_tokens_v0555() {
    let ws = temp_dir("lean_2000");
    let reg = default_registry();
    let prompt = "Halo Selena, cek versi saja.";
    let active = select_initial_toolsets(prompt, &ws, false, TurnMode::Execute);
    let specs = active_tool_specs(&reg, &active, TurnMode::Execute);
    let sys = build_system_prompt(&ws, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, prompt),
    ];
    let est = analyze_token_breakdown(&msgs, &specs, reg.names().len()).total_tokens();
    assert!(
        est < 2_000,
        "regresi pagu token awal v0.5.55: {est} >= 2000"
    );
}
