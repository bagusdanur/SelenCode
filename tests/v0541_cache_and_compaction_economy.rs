//! Tes regresi & efisiensi v0.5.41 — Penghematan Token Sesi Panjang & Persistensi Compaction:
//! 1. Giliran edit/coding pada sesi resume (`is_resumed_session = true`) TIDAK lagi melakukan
//!    sliding prune per langkah (`lean_resume`), sehingga prefiks pesan tetap 100% byte-identik
//!    di antara gelombang prune proaktif agar prompt cache provider menempel (~85–95%).
//! 2. `Store::replace_session_messages` mengganti riwayat pesan secara atomik (port Hermes
//!    `commit_compaction`), menyinkronkan indeks FTS5, meredaksi rahasia, dan mempertahankan
//!    baris `sessions`/`usage`/`review_runs`.
//! 3. Compaction di tengah `run_turn_mode` langsung mem-persist generasi pesan terkompresi ke
//!    SQLite sehingga `selen resume` berikutnya tidak memuat ulang ribuan pesan lama.
//! 4. Pagar ramping prompt awal agent utama (`< 2.000` token) tetap tak tersentuh.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_mode;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen_v0541_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct SnapshotProvider {
    replies: Mutex<Vec<AssistantReply>>,
    seen_snapshots: Mutex<Vec<Vec<Message>>>,
}

impl SnapshotProvider {
    fn new(mut replies: Vec<AssistantReply>) -> Self {
        replies.reverse();
        Self {
            replies: Mutex::new(replies),
            seen_snapshots: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for SnapshotProvider {
    fn model_name(&self) -> &str {
        "test-cache-model"
    }
    async fn stream_chat(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        self.seen_snapshots.lock().unwrap().push(messages.to_vec());
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| AssistantReply {
                text: "Selesai.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 1_200,
                    output_tokens: 40,
                    cache_read_tokens: 900,
                    cache_write_tokens: 0,
                }),
            }))
    }
}

#[tokio::test]
async fn resumed_edit_turn_keeps_prefix_byte_identical_across_steps_for_cache() {
    let dir = temp_dir("resume_cache");
    // Buat 8 berkas cukup besar (~2.200 char per berkas) untuk dibaca pada 8 ronde berturut-turut.
    for i in 1..=8 {
        std::fs::write(
            dir.join(format!("f{i}.txt")),
            format!("// FILE_{i}\n{}", format!("const v{i} = {i};\n").repeat(140)),
        )
        .unwrap();
    }

    let mut replies: Vec<AssistantReply> = Vec::new();
    for i in 1..=8 {
        replies.push(AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("rf_{i}"),
                name: "read_file".into(),
                args: json!({"path": format!("f{i}.txt")}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 2_000 + (i as u64) * 500,
                output_tokens: 30,
                cache_read_tokens: 1_500,
                cache_write_tokens: 0,
            }),
        });
    }
    replies.push(AssistantReply {
        text: "Semua file sudah diperiksa.".into(),
        tool_calls: vec![],
        finish_reason: Some("stop".into()),
        usage: None,
    });

    let prov = Arc::new(SnapshotProvider::new(replies));
    let reg = default_registry();
    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.is_resumed_session = true;
    ctx.context_limit_tokens = 200_000;
    // Ambang prune proaktif tinggi (80.000) agar belum masuk gelombang prune —
    // memverifikasi `lean_resume` TIDAK lagi melakukan sliding prune per-langkah pada giliran edit!
    ctx.tool_budget.proactive_prune_tokens = 80_000;

    let mut msgs = vec![
        Message::text(Role::System, build_system_prompt(&dir, &reg.specs())),
        Message::text(Role::User, "Giliran sebelumnya"),
        Message::text(Role::Assistant, "Oke giliran lama beres."),
    ];

    let _ = run_turn_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Perbaiki f1.txt sampai f8.txt sekarang",
        15,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    let snaps = prov.seen_snapshots.lock().unwrap();
    assert!(snaps.len() >= 9, "harus ada 9 panggilan LLM, dapat {}", snaps.len());

    // Kunci prompt cache: hasil `read_file` ronde 1 (`rf_1`) yang dikirim di langkah 2 HARUS
    // tetap 100% byte-identik sampai langkah ke-9 (tidak dipangkas oleh sliding prune per langkah!).
    let find_rf1 = |snap: &[Message]| -> String {
        for m in snap {
            if m.role == Role::Tool {
                for b in &m.content {
                    if let Block::ToolResult { id, content, .. } = b {
                        if id == "rf_1" {
                            return content.clone();
                        }
                    }
                }
            }
        }
        panic!("rf_1 tidak ditemukan");
    };
    let rf1_step2 = find_rf1(&snaps[1]);
    let rf1_step9 = find_rf1(&snaps[8]);
    assert!(
        rf1_step2.contains("// FILE_1"),
        "rf_1 harus memuat isi penuh FILE_1"
    );
    assert_eq!(
        rf1_step2, rf1_step9,
        "prefiks hasil read_file di giliran edit resume dilarang bermutasi per langkah sebelum gelombang prune!"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replace_session_messages_persists_compaction_and_updates_fts() {
    let dir = temp_dir("replace_msgs");
    let store = Store::open_at(&dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &dir.to_string_lossy(),
            "router",
            "ag/gemini-4-neon-high",
            "Sesi Maraton",
        )
        .unwrap();

    for i in 1..=60 {
        store
            .save_message(&sid, &Message::text(Role::User, format!("Pesan lama nomor {i}")))
            .unwrap();
        store
            .save_message(
                &sid,
                &Message::text(Role::Assistant, format!("Jawaban lama nomor {i}")),
            )
            .unwrap();
    }
    assert_eq!(store.load_messages(&sid).unwrap().len(), 120);

    // Ganti secara atomik ke generasi terkompresi (4 pesan, termasuk pengujian redaksi secret).
    let compacted = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(
            Role::User,
            "[Ringkasan sesi terkompresi] KATAKUNCI_UNIK_V0541 token=sk-secret1234567890abcdef123456",
        ),
        Message::text(Role::User, "Lanjutkan pekerjaan terakhir"),
        Message::text(Role::Assistant, "Siap melanjutkan dari checkpoint."),
    ];
    let written = store.replace_session_messages(&sid, &compacted).unwrap();
    assert_eq!(written, 4);

    let reloaded = store.load_messages(&sid).unwrap();
    assert_eq!(reloaded.len(), 4, "resume berikutnya wajib memuat 4 pesan terkompresi, bukan 120!");
    let joined: String = reloaded.iter().map(|m| m.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(!joined.contains("sk-secret1234567890abcdef123456"), "secret wajib teredaksi!");
    assert!(joined.contains("KATAKUNCI_UNIK_V0541"));

    // FTS5 wajib tersinkron ke generasi baru!
    let hits = store
        .search_sessions_fts("KATAKUNCI_UNIK_V0541", None, 5)
        .unwrap();
    assert!(!hits.is_empty(), "FTS5 harus menemukan teks hasil compaction");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn compaction_in_run_turn_persists_shrunk_history_to_sqlite() {
    let dir = temp_dir("persist_compact");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(
            &dir.to_string_lossy(),
            "router",
            "ag/gemini-4-neon-high",
            "Auto persist compaction",
        )
        .unwrap();

    let mut msgs = vec![Message::text(Role::System, "Kamu Selena")];
    for i in 1..=24 {
        let u = Message::text(
            Role::User,
            format!("Giliran {i}: {}", "uraian tugas sangat panjang ".repeat(45)),
        );
        let a = Message::text(
            Role::Assistant,
            format!("Jawaban {i}: {}", "penjelasan teknis panjang ".repeat(45)),
        );
        store.save_message(&sid, &u).unwrap();
        store.save_message(&sid, &a).unwrap();
        msgs.push(u);
        msgs.push(a);
    }
    let before_db_count = store.load_messages(&sid).unwrap().len();
    assert_eq!(before_db_count, 48);

    let prov = Arc::new(SnapshotProvider::new(vec![AssistantReply {
        text: "Ringkas & selesai.".into(),
        tool_calls: vec![],
        finish_reason: Some("stop".into()),
        usage: None,
    }]));
    let reg = default_registry();
    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.store = Some(Arc::clone(&store));
    ctx.session_id = Some(sid.clone());
    // Pasang jendela konteks kecil (4.000 token) agar `needs_compaction` pasti terpicu di step 0.
    ctx.context_limit_tokens = 4_000;
    ctx.tool_budget.proactive_prune_tokens = 0;

    let _ = run_turn_mode(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Lanjutkan tugas terakhir",
        5,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    let after_db_count = store.load_messages(&sid).unwrap().len();
    assert!(
        after_db_count < before_db_count,
        "compaction wajib langsung tersimpan ke SQLite (sebelum={before_db_count}, sesudah={after_db_count})"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0541() {
    let dir = temp_dir("lean_v0541");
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
