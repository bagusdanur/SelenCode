//! Uji regresi & penerimaan v0.5.63 — Penultimate-Budget Write Nudge (Selena Improvement)
//! + Auto-Clear Finished Todo & Dismiss Button (Web UI):
//! 1. `should_inject_review_final_step_hint` deterministik memicu hint tepat pada panggilan
//!    terakhir yang masih muat di dalam pagu `max_tokens`, tanpa menyala bila perubahan sudah
//!    ditulis atau anggaran masih longgar.
//! 2. End-to-end `run_background_review`: saat Call #1 & #2 membaca konteks (pola Termux #3),
//!    Call #3 menerima `REVIEW_FINAL_STEP_BUDGET_HINT` pada `Block::ToolResult` terakhir tanpa
//!    memutasi `FROZEN_REVIEW_SYSTEM_PROMPT` (cache prefiks utuh) dan langsung menyimpan `memory`.
//! 3. `GET /api/sessions/:id` otomatis mengosongkan `session.plan[]` bila seluruh tahap lama
//!    sudah `done` (100% tuntas), tetapi tetap menampilkan todo yang masih berjalan (`in_progress`/`pending`).
//! 4. Bundel SPA statis murni `assets/webui-spa.bin` memuat tombol tutup (`live-plan-dismiss`)
//!    tanpa node server (`Yt={"/":[2],"/login":[3]}`), dan prompt awal tetap `< 2.000` token.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::{
    run_background_review, should_inject_review_final_step_hint, DEFAULT_REVIEW_EVENT_MAX_TOKENS,
    FROZEN_REVIEW_SYSTEM_PROMPT, MAX_REVIEW_FORK_STEPS, REVIEW_FINAL_STEP_BUDGET_HINT,
};
use selencode::config::{Config, ProviderCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

fn env_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0563_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn prod_config(model: &str) -> Config {
    let mut cfg = Config::empty();
    cfg.default_provider = "router".into();
    cfg.providers.insert(
        "router".into(),
        ProviderCfg {
            kind: "openai".into(),
            base_url: Some("https://example.invalid/v1".into()),
            model: model.into(),
            models: Vec::new(),
            api_key_env: "DUMMY".into(),
            api_key: None,
            price_in: None,
            price_out: None,
            context_limit: None,
            fallback: Vec::new(),
        },
    );
    cfg
}

struct RecordingReviewProvider {
    model: String,
    replies: Mutex<Vec<AssistantReply>>,
    recorded_calls: Mutex<Vec<Vec<Message>>>,
}

impl RecordingReviewProvider {
    fn new(model: &str, mut replies: Vec<AssistantReply>) -> Self {
        replies.reverse();
        Self {
            model: model.to_string(),
            replies: Mutex::new(replies),
            recorded_calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for RecordingReviewProvider {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn stream_chat(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        self.recorded_calls.lock().unwrap().push(messages.to_vec());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| AssistantReply {
                text: "TIDAK_BERUBAH: selesai".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 5_000,
                    output_tokens: 80,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            });
        Ok(reply)
    }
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

#[test]
fn v0563_should_inject_review_final_step_hint_unit_matrix() {
    const TIGHT_BUDGET: u64 = 27_000;
    // 1. Bila perubahan sudah ditulis -> jangan pernah injeksi hint lagi.
    assert!(!should_inject_review_final_step_hint(
        20_000,
        6_000,
        TIGHT_BUDGET,
        2,
        true
    ));

    // 2. Anggaran masih longgar (seperti Call #1 Termux #3: spent=4774, next=5500, max=27000) -> false.
    assert!(!should_inject_review_final_step_hint(
        4_774,
        5_500,
        TIGHT_BUDGET,
        0,
        false
    ));

    // 3. Panggilan kedua dari terakhir (pola persis Termux #3 review #15-17: spent=10351, next=8300, max=27000)
    //    -> sisa sesudah Call #3 hanya 8349 < 8300 * 1.1 (9130) -> WAJIB true!
    assert!(should_inject_review_final_step_hint(
        10_351,
        8_300,
        TIGHT_BUDGET,
        1,
        false
    ));

    // 4. Pola Termux #3 review #12-14: spent=14949, next=8900, max=27000 -> sisa 3151 < 9790 -> WAJIB true!
    assert!(should_inject_review_final_step_hint(
        14_949,
        8_900,
        TIGHT_BUDGET,
        1,
        false
    ));

    // 5. Langkah mendekati batas MAX_REVIEW_FORK_STEPS (completed_step + 2 >= MAX) -> WAJIB true!
    assert!(should_inject_review_final_step_hint(
        2_000,
        1_000,
        100_000,
        MAX_REVIEW_FORK_STEPS.saturating_sub(2),
        false
    ));
}

#[tokio::test]
async fn v0563_review_final_step_hint_injects_on_penultimate_budget_and_commits_memory() {
    let _guard = env_lock().lock().await;

    let data_root = temp_dir("rev_hint_data");
    let proj_dir = temp_dir("rev_hint_proj");
    let cwd_str = proj_dir.to_string_lossy().to_string();
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe {
        std::env::set_var("SELENCODE_DATA_DIR", &data_root);
    }

    let store = Store::open_at(&data_root.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &cwd_str,
            "router",
            "oc/deepseek-v4.1-flash-free",
            "Review final step hint test",
        )
        .unwrap();

    let msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, "Tolong rapikan skrip rilis proyek ini."),
        Message::text(Role::Assistant, "Saya langsung jalankan deploy ya."),
        Message::text(
            Role::User,
            "Koreksi! Bukan begitu — mulai sekarang selalu jalankan `cargo check` sebelum rilis agar tidak gagal build.",
        ),
        Message::text(Role::Assistant, "Baik, saya catat dan perbaiki."),
    ];

    let mut cfg = prod_config("oc/deepseek-v4.1-flash-free");
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    // Override eksplisit pagu ketat 27.000 untuk menguji injeksi sinyal langkah terakhir.
    cfg.review.max_tokens = 27_000;

    // Simulasikan pola Termux #3:
    // - Call #1 (step 0): membaca `skills_list` (7.800 + 200 = 8.000 token -> sisa longgar, belum ada hint)
    // - Call #2 (step 1): membaca `read_session_transcript` (8.500 + 200 = 8.700 token -> total 16.700 ->
    //   panggilan #3 adalah panggilan terakhir yang masih muat di 27.000 -> hint WAJIB disuntikkan!)
    // - Call #3 (step 2): menerima hint dan langsung memanggil `memory` (add) sehingga tersimpan bersih!
    let prov = Arc::new(RecordingReviewProvider::new(
        "oc/deepseek-v4.1-flash-free",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "skills_list".into(),
                    args: json!({}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 7_800,
                    output_tokens: 200,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "read_session_transcript".into(),
                    args: json!({"offset": 0, "limit": 20}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 8_500,
                    output_tokens: 200,
                    cache_read_tokens: 7_500,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c3".into(),
                    name: "memory".into(),
                    args: json!({
                        "action": "add",
                        "target": "memory",
                        "content": "Selalu jalankan cargo check sebelum merilis agar build tidak gagal."
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 8_600,
                    output_tokens: 180,
                    cache_read_tokens: 8_200,
                    cache_write_tokens: 0,
                }),
            },
        ],
    ));

    let outcome = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("Call #3 yang menerima hint terakhir wajib berhasil menyimpan memory!");

    assert_eq!(outcome.applied.len(), 1);
    assert!(
        outcome
            .report_message
            .as_deref()
            .unwrap_or("")
            .contains("Selena improvement"),
        "report_message={:?}",
        outcome.report_message
    );

    let calls = prov.recorded_calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        3,
        "wajib tepat 3 panggilan (Call #4 dihentikan bersih karena sudah di atas pagu event)"
    );

    // Prefiks sistem BEKU wajib byte-identik di seluruh panggilan (0 cache break!)
    for (idx, call_msgs) in calls.iter().enumerate() {
        assert_eq!(
            call_msgs[0].plain_text(),
            FROZEN_REVIEW_SYSTEM_PROMPT,
            "system prompt pada panggilan #{idx} tidak boleh dimutasi!"
        );
    }

    let tool_result_text = |msg: &Message| -> String {
        msg.content
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Call #2 belum boleh memiliki hint karena masih punya ruang untuk Call #3
    let call2_last = tool_result_text(calls[1].last().unwrap());
    assert!(
        !call2_last.contains(REVIEW_FINAL_STEP_BUDGET_HINT),
        "Call #2 belum sempit, tidak boleh ada hint: {call2_last}"
    );

    // Call #3 WAJIB menerima REVIEW_FINAL_STEP_BUDGET_HINT di hasil tool terakhir!
    let call3_last = tool_result_text(calls[2].last().unwrap());
    assert!(
        call3_last.contains(REVIEW_FINAL_STEP_BUDGET_HINT),
        "Call #3 wajib menerima hint langkah terakhir: {call3_last}"
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0563_web_session_autoclears_all_done_plan_while_keeping_unfinished_plan() {
    let dir = temp_dir("web_plan_autoclear");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());

    // Sesi A: seluruh tahap todo sudah `done` (100% tuntas) -> wajib dikosongkan saat dibuka ulang!
    let sid_done = store
        .create_session(&dir.to_string_lossy(), "router", "mock-v0563", "Sesi Selesai")
        .unwrap();
    store
        .save_message(
            &sid_done,
            &Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse {
                    id: "up_done".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Redesign halaman utama", "status": "done"},
                            {"text": "Bangun ulang SPA", "status": "done"}
                        ]
                    }),
                }],
            },
        )
        .unwrap();

    // Sesi B: masih ada tahap `in_progress` / `pending` -> wajib tetap ditampilkan!
    let sid_active = store
        .create_session(&dir.to_string_lossy(), "router", "mock-v0563", "Sesi Aktif")
        .unwrap();
    store
        .save_message(
            &sid_active,
            &Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse {
                    id: "up_act".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Analisis tombol rusak", "status": "done"},
                            {"text": "Perbaiki event handler", "status": "in_progress"}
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
        active_model: "mock-v0563".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "mock-v0563".into(),
            label: "mock-v0563".into(),
        }],
    };
    let handle = start_web_server(cfg, store.clone(), Arc::new(NoopExecutor))
        .await
        .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let done_detail: Value = client
        .get(format!("{base}/api/sessions/{sid_done}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        done_detail["session"]["plan"].as_array().unwrap().len(),
        0,
        "todo lama yang sudah 100% done wajib otomatis bersih saat sesi dibuka ulang!"
    );

    let active_detail: Value = client
        .get(format!("{base}/api/sessions/{sid_active}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let active_plan = active_detail["session"]["plan"].as_array().unwrap();
    assert_eq!(
        active_plan.len(),
        2,
        "todo yang masih berjalan wajib tetap tampil saat sesi dibuka ulang"
    );
    assert_eq!(active_plan[1]["status"], "in_progress");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v0563_embedded_spa_has_dismiss_button_initial_sessions_pure_spa_and_lean_prompt_under_2000() {
    let paths = ui_assets::embedded_paths();
    let mut saw_dismiss = false;
    let mut saw_initial_sessions_hydration = false;
    let mut saw_pure_spa_routes = false;
    for path in &paths {
        if let Some(bytes) = ui_assets::lookup_embedded(path) {
            let text = String::from_utf8_lossy(bytes);
            if text.contains("live-plan-dismiss") {
                saw_dismiss = true;
            }
            if text.contains("sqliteSessions") && text.contains("initialScope") {
                saw_initial_sessions_hydration = true;
            }
            if path.contains("entry/app.") && text.contains(r#"Yt={"/":[2],"/login":[3]}"#) {
                saw_pure_spa_routes = true;
            }
        }
    }
    assert!(
        saw_dismiss,
        "bundel assets/webui-spa.bin wajib memuat tombol tutup .live-plan-dismiss"
    );
    assert!(
        saw_initial_sessions_hydration,
        "bundel assets/webui-spa.bin wajib memuat hidrasi sesi awal `sqliteSessions` + fallback `initialScope`"
    );
    assert!(
        saw_pure_spa_routes,
        "bundel assets/webui-spa.bin wajib tetap SPA statis murni tanpa server node"
    );

    let dir = temp_dir("lean_prompt");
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
    assert!(
        bd.total_tokens() < 2_000,
        "prompt awal tugas ringan wajib tetap < 2.000 token: {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
