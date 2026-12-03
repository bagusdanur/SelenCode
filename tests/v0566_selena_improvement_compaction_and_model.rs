//! Uji otomatis SelenCode v0.5.66 — Perbaikan Selena Improvement:
//! 1. `replace_session_messages` (compaction & `/rewind`) menyesuaikan watermark `covered_msg_count`
//!    sehingga sesi panjang pasca-compaction tidak pernah terkunci permanen di `AlreadyReviewed`.
//! 2. Sesi lama yang sudah sempat ter-compaction di DB sebelum `v0.5.66` (`covered_msg_count > messages.len()`
//!    dengan pesan baru lebih mutakhir dari `review_runs.created_at`) tetap lolos `check_review_eligibility`.
//! 3. `last_reviewed_msg_count` mengambil baris review TERBARU (`ORDER BY id DESC LIMIT 1`),
//!    bukan `MAX(covered_msg_count)` prapemadatan.
//! 4. Kegagalan provider di Call #1 review tercatat ke `last_review_skip` (`provider_error`)
//!    agar terdiagnosis di `/review status` dan `/doctor`.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::review::{
    check_review_eligibility, run_background_review, ReviewSkipReason,
};
use selencode::config::{Config, ProviderCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolSpec,
};
use selencode::store::Store;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen-v0566-{label}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_with_primary(model: &str) -> Config {
    let mut cfg = Config::empty();
    cfg.default_provider = "main".into();
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    cfg.review.min_tool_calls = 2;
    cfg.providers.insert(
        "main".into(),
        ProviderCfg {
            kind: "openai".into(),
            base_url: Some("https://example.com/v1".into()),
            model: model.into(),
            models: Vec::new(),
            api_key_env: String::new(),
            api_key: Some("test-key".into()),
            price_in: None,
            price_out: None,
            context_limit: None,
            fallback: Vec::new(),
        },
    );
    cfg
}

fn substantive_turn_messages(extra_user: &str) -> Vec<Message> {
    vec![
        Message::text(Role::User, "tolong rapikan css proyek ini"),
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
        Message::text(Role::Assistant, "Sudah selesai dirapikan."),
        Message::text(Role::User, extra_user),
        Message::text(Role::Assistant, "Baik, saya perbaiki sekarang sesuai koreksi."),
    ]
}

#[test]
fn replace_session_messages_clamps_review_watermark_and_unblocks_post_compaction_review() {
    let dir = temp_dir("clamp-watermark");
    let db = dir.join("selen.db");
    let store = Store::open_at(&db).unwrap();
    let cfg = config_with_primary("oc/deepseek-v4.1-flash-free");
    let cwd = dir.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd, "main", "oc/deepseek-v4.1-flash-free", "KasKu")
        .unwrap();

    // Simulasikan sesi panjang yang sebelumnya pernah direview pada pesan ke-309.
    store
        .record_review_run_with_coverage(
            &sid,
            &cwd,
            "oc/deepseek-v4.1-flash-free",
            "💾 Selena improvement: catatan lama",
            true,
            1000,
            100,
            0,
            0,
            309,
        )
        .unwrap();
    assert_eq!(store.last_reviewed_msg_count(&sid).unwrap(), 309);

    // Compaction menyusutkan riwayat menjadi 4 pesan ringkas.
    let compacted = vec![
        Message::text(Role::System, "system"),
        Message::text(Role::User, "[RINGKASAN]"),
        Message::text(Role::Assistant, "Siap lanjut."),
        Message::text(Role::User, "tolong buat tema claymorphism"),
    ];
    store.replace_session_messages(&sid, &compacted).unwrap();
    assert_eq!(
        store.last_reviewed_msg_count(&sid).unwrap(),
        4,
        "replace_session_messages wajib mengecilkan covered_msg_count lama ke panjang snapshot baru"
    );

    // Tanpa pesan baru lagi -> tetap AlreadyReviewed (anti-spam pasca /compact).
    assert_eq!(
        check_review_eligibility(&cfg, &store, &sid, &compacted),
        Err(ReviewSkipReason::AlreadyReviewed)
    );

    // Sesudah giliran baru substantif ditambahkan (4 -> 10 pesan) -> langsung lolos!
    let mut after_turn = compacted;
    after_turn.extend(substantive_turn_messages(
        "salah, jangan pakai flat shadow, pakai claymorphism 3D!",
    ));
    store.save_messages(&sid, &after_turn[4..]).unwrap();
    assert!(
        check_review_eligibility(&cfg, &store, &sid, &after_turn).is_ok(),
        "sesudah compaction + giliran baru, review wajib langsung eligible"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_already_compacted_session_with_newer_messages_is_not_blocked_and_uses_latest_watermark() {
    let dir = temp_dir("legacy-compacted");
    let db = dir.join("selen.db");
    let store = Store::open_at(&db).unwrap();
    let cfg = config_with_primary("oc/deepseek-v4.1-flash-free");
    let cwd = dir.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd, "main", "oc/deepseek-v4.1-flash-free", "KasKu legacy")
        .unwrap();

    // Simulasikan DB produksi pra-v0.5.66: review lama punya covered_msg_count = 309
    // dengan timestamp lebih tua, sementara tabel messages sudah ter-compaction menjadi 6 pesan baru.
    store
        .record_review_run_with_coverage(
            &sid,
            &cwd,
            "ag/gemini-4-neon-medium",
            "",
            true,
            2000,
            100,
            0,
            0,
            309,
        )
        .unwrap();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE review_runs SET created_at = '2026-01-01T00:00:00Z' WHERE session_id = ?1",
            rusqlite::params![&sid],
        )
        .unwrap();
    }

    let msgs = substantive_turn_messages("jangan ulangi bug ini lagi, selalu cek dark mode!");
    store.save_messages(&sid, &msgs).unwrap();
    assert!(store.has_messages_newer_than_last_review(&sid).unwrap());

    assert!(
        check_review_eligibility(&cfg, &store, &sid, &msgs).is_ok(),
        "sesi legacy yang sudah ter-compaction dengan pesan lebih baru tidak boleh terblokir AlreadyReviewed"
    );

    // Setelah review pasca-compaction selesai dengan covered_msg_count = 6,
    // watermark terbaru HARUS 6 (bukan 309 dari MAX historis).
    store
        .record_review_run_with_coverage(
            &sid,
            &cwd,
            "oc/deepseek-v4.1-flash-free",
            "💾 Selena improvement: memory diperbarui",
            true,
            1500,
            120,
            0,
            0,
            msgs.len(),
        )
        .unwrap();
    assert_eq!(store.last_reviewed_msg_count(&sid).unwrap(), msgs.len());
    assert_eq!(
        check_review_eligibility(&cfg, &store, &sid, &msgs),
        Err(ReviewSkipReason::AlreadyReviewed)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

struct FailingReviewProvider;

#[async_trait]
impl Provider for FailingReviewProvider {
    fn model_name(&self) -> &str {
        "oc/deepseek-v4.1-flash-free"
    }
    async fn stream_chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        anyhow::bail!("HTTP 403 Forbidden: simulated provider quota error")
    }
}

#[tokio::test]
async fn provider_error_on_first_review_call_is_recorded_in_last_review_skip() {
    let dir = temp_dir("provider-err");
    let db = dir.join("selen.db");
    let store = Store::open_at(&db).unwrap();
    let cfg = config_with_primary("oc/deepseek-v4.1-flash-free");
    let cwd_str = dir.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd_str, "main", "oc/deepseek-v4.1-flash-free", "Err test")
        .unwrap();
    let msgs = substantive_turn_messages("salah, bukan itu maksud saya!");
    store.save_messages(&sid, &msgs).unwrap();

    let out = run_background_review(
        Arc::new(FailingReviewProvider),
        &cfg,
        &store,
        &dir,
        &sid,
        &msgs,
        true,
    )
    .await
    .unwrap();
    assert!(out.is_none());

    let (reason, detail, _ts) = store
        .get_last_review_skip()
        .unwrap()
        .expect("last_review_skip harus mencatat provider_error");
    assert_eq!(reason, "provider_error");
    assert!(detail.contains("403"));

    let _ = std::fs::remove_dir_all(&dir);
}
