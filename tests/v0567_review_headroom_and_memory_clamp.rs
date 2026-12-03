//! Uji otomatis SelenCode v0.5.67 — Selena Improvement:
//! 1. `memory(add)` yang sedikit melebihi 320 karakter otomatis dipangkas bersih di batas kata
//!    sehingga tidak membuang langkah terakhir dengan error validasi.
//! 2. Alias aksi natural (`save`/`write` -> `add`) diterima pada review fork tool `memory`.
//! 3. Headroom Call #1 (`3_000` pada pagu 9.000) menjaga Call #1 ramping sehingga fork multi-langkah
//!    berakhir dengan komitmen `memory`/`skill_manage` di dalam `27.000` token + `FROZEN_REVIEW_SYSTEM_PROMPT` utuh.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::review::{
    build_pruned_review_prompt_with_reads_for_session, estimate_review_request_tokens,
    run_background_review, FROZEN_REVIEW_SYSTEM_PROMPT, MAX_REVIEW_CALL_INPUT_TOKENS,
};
use selencode::config::{Config, ProviderCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, Mutex};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen-v0567-{label}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct WordyMemoryAndRetryProv {
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for WordyMemoryAndRetryProv {
    fn model_name(&self) -> &str {
        "ds/deepseek-v4.1-flash"
    }
    async fn stream_chat(
        &self,
        msgs: &[Message],
        tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        let est = estimate_review_request_tokens(msgs, tools);
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            let long_rule = format!(
                "KasKu CSS layout: tombol FAB pojok kanan bawah wajib menyisakan padding-bottom ekstra pada daftar transaksi desktop dan mobile {}",
                "agar chip nominal akhir tidak pernah tertutup maupun tersentuh ".repeat(5)
            );
            assert!(long_rule.chars().count() > 340);
            Ok(AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "m1".into(),
                    name: "memory".into(),
                    args: json!({
                        "action": "save",
                        "target": "memory",
                        "content": long_rule
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: est,
                    output_tokens: 90,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            })
        } else {
            Ok(AssistantReply {
                text: "Aturan layout KasKu sudah disimpan.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: est,
                    output_tokens: 20,
                    cache_read_tokens: est / 2,
                    cache_write_tokens: 0,
                }),
            })
        }
    }
}

#[tokio::test]
async fn review_memory_save_alias_and_long_entry_clamp_commit_cleanly() {
    let _g = env_lock().lock().await;
    let dir = temp_dir("mem-clamp");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_dir) };

    let store = Store::open_at(&dir.join("selen.db")).unwrap();
    let mut cfg = Config::empty();
    cfg.default_provider = "main".into();
    cfg.review.cooldown_mins = 0;
    cfg.providers.insert(
        "main".into(),
        ProviderCfg {
            kind: "openai".into(),
            base_url: Some("https://example.com/v1".into()),
            model: "ds/deepseek-v4.1-flash".into(),
            models: Vec::new(),
            api_key_env: String::new(),
            api_key: Some("k".into()),
            price_in: None,
            price_out: None,
            context_limit: None,
            fallback: Vec::new(),
        },
    );
    let cwd = dir.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd, "main", "ds/deepseek-v4.1-flash", "KasKu")
        .unwrap();
    let msgs = vec![
        Message::text(
            Role::User,
            "Salah, koreksi layout: jangan biarkan FAB menumpuk chip nominal.",
        ),
        Message {
            role: Role::Assistant,
            content: vec![
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    args: json!({"path": "src/app.css"}),
                },
                Block::ToolUse {
                    id: "t2".into(),
                    name: "edit_file".into(),
                    args: json!({"path": "src/app.css"}),
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                Block::ToolResult {
                    id: "t1".into(),
                    content: "ok".into(),
                    is_error: false,
                },
                Block::ToolResult {
                    id: "t2".into(),
                    content: "ok".into(),
                    is_error: false,
                },
            ],
        },
        Message::text(Role::Assistant, "Sudah diperbaiki di src/app.css."),
    ];
    store.save_messages(&sid, &msgs).unwrap();

    let (sys, user, _) =
        build_pruned_review_prompt_with_reads_for_session(&dir, &store, Some(&sid), &msgs, 5_400);
    assert_eq!(sys, FROZEN_REVIEW_SYSTEM_PROMPT);
    assert!(user.contains("sudah lengkap untuk keputusan awal"));

    let out = run_background_review(
        Arc::new(WordyMemoryAndRetryProv {
            calls: AtomicUsize::new(0),
        }),
        &cfg,
        &store,
        &dir,
        &sid,
        &msgs,
        true,
    )
    .await
    .unwrap()
    .expect("review harus langsung sukses menulis memory");

    assert!(out.max_call_input_tokens <= MAX_REVIEW_CALL_INPUT_TOKENS);
    assert!(out
        .report_message
        .as_deref()
        .unwrap_or("")
        .contains("Selena improvement"));

    let mem_txt = std::fs::read_to_string(data_dir.join("memory").join("memory.md"))
        .or_else(|_| {
            std::fs::read_to_string(
                data_dir
                    .join("selencode")
                    .join("memory")
                    .join("memory.md"),
            )
        })
        .unwrap();
    assert!(mem_txt.contains("KasKu CSS layout"));

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&dir);
}
