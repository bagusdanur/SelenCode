//! Uji regresi `v0.5.76` — Ekonomi Konteks Berbasis Tekanan ala Hermes:
//! 1. Compaction berbasis tekanan murni terhadap jendela model aktif (`limit - max_output_tokens`,
//!    fraksi 50%, TANPA angka mati `.min(200_000)`): model 1M -> ~516k, 200k -> ~92k, 128k -> ~56k.
//! 2. Prune proaktif & `lean_resume` mengikuti tekanan jendela model aktif: nol pengetatan pada
//!    konteks longgar; `lean_resume` hanya aktif saat riwayat >= 25% jendela efektif.
//! 3. Fork review/improvement (`run_background_review`) berbasis tekanan jendela model aktif
//!    (`review_context_derived_budget` = 75% jendela, maks 600k, `MAX_REVIEW_FORK_STEPS = 16`,
//!    `skill_view` utuh hingga 24k char) — satu siklus review nyata dengan skill 14k & >35k token
//!    total berjalan tuntas tanpa mati di pagu 9k/27k lama!
//! 4. Sesi panjang yang mendekati jendela model aktif memicu compaction berbasis tekanan dan tetap
//!    koheren sampai tuntas.
//! 5. Pelaporan menggantikan penolakan: setiap giliran & penutup sesi memancarkan total token +
//!    jumlah panggilan (`format_turn_usage_summary_line` & `UiEvent::Info`).

use async_trait::async_trait;
use selencode::agent::context::{
    compaction_threshold_tokens, compaction_threshold_tokens_for_model,
    proactive_prune_pressure_threshold, should_use_lean_resume,
    DEFAULT_COMPACTION_THRESHOLD_PERCENT, PROACTIVE_PRUNE_DEFAULT_SENTINEL,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::{
    review_context_derived_budget, run_background_review, DEFAULT_REVIEW_EVENT_MAX_TOKENS,
    MAX_REVIEW_FORK_STEPS, REVIEW_MAX_INPUT_TOKENS_CAP,
};
use selencode::agent::{
    format_turn_usage_summary_line, run_turn_counted_with_ui, run_turn_mode, UiEvent,
};
use selencode::config::{Config, ToolBudgetCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "selencode_v0576_{}_{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct ScriptedProvider {
    model: String,
    replies: Vec<AssistantReply>,
    idx: AtomicUsize,
    seen_msgs: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(model: &str, replies: Vec<AssistantReply>) -> Self {
        Self {
            model: model.to_string(),
            replies,
            idx: AtomicUsize::new(0),
            seen_msgs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn stream_chat(
        &self,
        msgs: &[Message],
        _tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
    ) -> anyhow::Result<AssistantReply> {
        self.seen_msgs.lock().unwrap().push(msgs.to_vec());
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        let reply = self
            .replies
            .get(i)
            .cloned()
            .unwrap_or_else(|| AssistantReply {
                text: "Selesai.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 1_500,
                    output_tokens: 40,
                    cache_read_tokens: 750,
                    cache_write_tokens: 0,
                }),
            });
        if !reply.text.is_empty() {
            let _ = tx.send(StreamEvent::Token(reply.text.clone())).await;
        }
        Ok(reply)
    }
}

#[test]
fn pressure_thresholds_scale_with_active_model_window_without_dead_caps() {
    // 1. Compaction: murni 50% jendela efektif (`limit - max_output`), nol angka mati `.min(200_000)`!
    assert_eq!(compaction_threshold_tokens(1_048_576), 524_288);
    assert_eq!(
        compaction_threshold_tokens_for_model(1_048_576, 16_384, DEFAULT_COMPACTION_THRESHOLD_PERCENT),
        516_096
    );
    assert_eq!(
        compaction_threshold_tokens_for_model(200_000, 16_384, DEFAULT_COMPACTION_THRESHOLD_PERCENT),
        91_808
    );
    assert_eq!(
        compaction_threshold_tokens_for_model(128_000, 16_384, DEFAULT_COMPACTION_THRESHOLD_PERCENT),
        55_808
    );
    assert_eq!(
        compaction_threshold_tokens_for_model(32_768, 8_192, DEFAULT_COMPACTION_THRESHOLD_PERCENT),
        12_288
    );

    // 2. Proactive prune default mengikuti 85% ambang compaction model aktif (bukan angka mati 96k di model 1M!)
    let def_sentinel = ToolBudgetCfg::default().proactive_prune_tokens;
    assert_eq!(def_sentinel, PROACTIVE_PRUNE_DEFAULT_SENTINEL);
    let p_1m = proactive_prune_pressure_threshold(1_048_576, 16_384, def_sentinel);
    let p_200k = proactive_prune_pressure_threshold(200_000, 16_384, def_sentinel);
    let p_128k = proactive_prune_pressure_threshold(128_000, 16_384, def_sentinel);
    assert!(p_1m > 400_000, "model 1M tidak boleh di-prune prematur di 96k, dapat {p_1m}");
    assert!(p_200k > 75_000 && p_200k < 91_808, "p_200k={p_200k}");
    assert!(p_128k > 45_000 && p_128k < 55_808, "p_128k={p_128k}");
    assert_eq!(proactive_prune_pressure_threshold(128_000, 16_384, 0), 0);

    // 3. `should_use_lean_resume`: konteks longgar (<25% jendela efektif) => FALSE; konteks berat => TRUE!
    let small_hist = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "halo"),
        Message::text(Role::Assistant, "siap, ini balasan singkat 100 kata."),
    ];
    assert!(
        !should_use_lean_resume(&small_hist, 128_000, 16_384),
        "sesi resume ringan di model 128k tidak boleh diperas oleh lean_resume"
    );
    let heavy_hist: Vec<Message> = (0..40)
        .map(|i| Message::text(Role::User, format!("pesan-{i}: {}", "x".repeat(3_500))))
        .collect();
    assert!(
        should_use_lean_resume(&heavy_hist, 128_000, 16_384),
        "sesi resume berat (>= 25% jendela 128k) wajib mengaktifkan lean_resume berbasis tekanan"
    );
    assert!(
        !should_use_lean_resume(&heavy_hist, 1_048_576, 16_384),
        "riwayat ~35k token di model 1M (< 10% jendela) masih longgar — tidak boleh diperas!"
    );

    // 4. Review fork budget berbasis 75% jendela konteks model aktif (port Hermes `background_review.py`)
    assert_eq!(MAX_REVIEW_FORK_STEPS, 16);
    assert_eq!(review_context_derived_budget("ds/deepseek-flash", 0), (96_000, 72_000));
    assert_eq!(
        review_context_derived_budget("claude-sonnet-4", DEFAULT_REVIEW_EVENT_MAX_TOKENS),
        (150_000, 112_500)
    );
    assert_eq!(
        review_context_derived_budget("gemini-2.5-pro", 0),
        (REVIEW_MAX_INPUT_TOKENS_CAP, 450_000)
    );
    // Override kustom eksplisit tetap dihormati
    assert_eq!(review_context_derived_budget("ds/deepseek-flash", 27_000), (27_000, 27_000));
}

#[tokio::test]
async fn loose_resumed_session_preserves_full_history_and_described_skill_index() {
    let dir = temp_dir("loose-resume");
    let fd_dir = dir.join(".selencode").join("skills").join("design").join("frontend-design");
    std::fs::create_dir_all(&fd_dir).unwrap();
    std::fs::write(
        fd_dir.join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain frontend/UI production-grade dengan identitas visual khas\n---\n# Frontend\n",
    )
    .unwrap();

    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.is_resumed_session = true;
    ctx.context_limit_tokens = 128_000;

    // Riwayat sebelumnya ringan (~300 token << 25% dari 128k) dengan system prompt asli berdeskripsi!
    let orig_sys = "Kamu Selena\n<available_skills>\n  - frontend-design: Desain frontend/UI production-grade\n</available_skills>";
    let mut msgs = vec![
        Message::text(Role::System, orig_sys),
        Message::text(Role::User, "Buatkan sketsa awal"),
        Message::text(Role::Assistant, "Sketsa awal dengan DETAIL_UTUH_TANPA_PERAS sudah selesai."),
    ];
    let prov = Arc::new(ScriptedProvider::new(
        "ds/deepseek-flash",
        vec![AssistantReply {
            text: "Lanjut tanpa kehilangan konteks.".into(),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: Some(Usage {
                input_tokens: 1_800,
                output_tokens: 30,
                cache_read_tokens: 1_200,
                cache_write_tokens: 0,
            }),
        }],
    ));
    let reg = default_registry();
    let _ = run_turn_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Tambahkan tombol ekspor PDF.",
        4,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    let sent = &prov.seen_msgs.lock().unwrap()[0];
    let joined: String = sent.iter().map(|m| m.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(
        joined.contains("Desain frontend/UI production-grade"),
        "sesi resume longgar (<25% jendela) wajib menjaga indeks berdeskripsi utuh: {joined}"
    );
    assert!(
        joined.contains("DETAIL_UTUH_TANPA_PERAS"),
        "sesi resume longgar tidak boleh memotong riwayat sebelumnya: {joined}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn background_review_completes_14k_skill_patch_above_legacy_27k_cap() {
    let dir = temp_dir("review-pressure-budget");
    let sk_dir = dir.join(".selencode").join("skills").join("ops").join("deploy-guide");
    std::fs::create_dir_all(&sk_dir).unwrap();

    // Bangun skill besar ~14.000 char dengan baris target patch di bagian PALING AKHIR!
    // (Di v0.5.75 lama, `skill_view` review dipotong 2.200 char + pagu 9k/27k membuat siklus ini mati!)
    let mut big_skill = String::from(
        "---\nname: deploy-guide\ndescription: Panduan deploy layanan produksi lengkap\n---\n# Deploy Guide\n\n",
    );
    for i in 1..=165 {
        big_skill.push_str(&format!(
            "## Langkah {i:03}\nJalankan pemeriksaan standar nomor {i:03} sebelum memindahkan artefak rilis ke server produksi.\n\n"
        ));
    }
    big_skill.push_str("## Penutup\nKirim artefak ke /tmp/staging.\n");
    assert!(big_skill.chars().count() > 13_500);
    std::fs::write(sk_dir.join("SKILL.md"), &big_skill).unwrap();

    let store = Store::open_at(&dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(&dir.to_string_lossy(), "9router", "ds/deepseek-flash", "uji")
        .unwrap();

    let mut cfg = Config::empty();
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    // Pakai default (tidak dibatasi 27.000!) -> turun otomatis 75% dari jendela 128k (96.000 tok)!
    cfg.aux.review_model = Some("ds/deepseek-flash".into());

    let hist = vec![
        Message::text(
            Role::User,
            "Koreksi penting! Jangan kirim ke /tmp/staging, mulai sekarang wajib kirim ke /var/lib/releases karena /tmp hilang saat reboot.",
        ),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "t1".into(),
                name: "run_shell".into(),
                args: json!({"cmd": "echo deploy"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "t1".into(),
                content: "exit code: 0\ndeploy ok".into(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "Siap, sudah dikirim ke /var/lib/releases."),
    ];

    // Simulasikan 3 panggilan review dengan total token 36.000 (> pagu lama 27.000!)
    // yang membaca seluruh skill 14k via `skill_view` lalu mem-patch baris akhir!
    let prov = Arc::new(ScriptedProvider::new(
        "ds/deepseek-flash",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "rv_sv".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "deploy-guide"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 12_000,
                    output_tokens: 100,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "rv_patch".into(),
                    name: "skill_manage".into(),
                    args: json!({
                        "action": "patch",
                        "name": "deploy-guide",
                        "old_text": "Kirim artefak ke /tmp/staging.",
                        "new_text": "Kirim artefak ke /var/lib/releases (bukan /tmp/staging).",
                        "reason": "koreksi jalur rilis agar tidak hilang saat reboot"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 15_000,
                    output_tokens: 120,
                    cache_read_tokens: 10_000,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: "Skill deploy-guide berhasil diperbarui.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 15_500,
                    output_tokens: 80,
                    cache_read_tokens: 14_000,
                    cache_write_tokens: 0,
                }),
            },
        ],
    ));

    let outcome = run_background_review(prov.clone(), &cfg, &store, &dir, &sid, &hist, true)
        .await
        .unwrap()
        .expect("siklus review wajib tuntas tanpa mati di pagu 9k/27k lama");

    // Pastikan `skill_view` di dalam fork review memuat bagian akhir skill 14k secara utuh di Block::ToolResult!
    let seen = prov.seen_msgs.lock().unwrap();
    let sv_result = seen[1]
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            Block::ToolResult { id, content, .. } if id == "rv_sv" => Some(content.as_str()),
            _ => None,
        })
        .expect("hasil ToolResult skill_view (rv_sv) wajib hadir di panggilan ke-2 fork review");
    assert!(
        sv_result.chars().count() > 13_500 && sv_result.contains("Kirim artefak ke /tmp/staging."),
        "skill_view di fork review wajib melihat seluruh SKILL.md 14k termasuk bagian akhir (bukan terpotong 2.200 char!), len={}",
        sv_result.chars().count()
    );
    // Pastikan patch benar-benar tertulis di disk & total token (> 42k) tercatat tanpa ditolak!
    let updated = std::fs::read_to_string(sk_dir.join("SKILL.md")).unwrap();
    assert!(updated.contains("/var/lib/releases"));
    assert!(!updated.contains("Kirim artefak ke /tmp/staging."));
    assert!(outcome.input_tokens >= 40_000);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn long_session_compacts_under_pressure_and_emits_closing_usage_report() {
    let dir = temp_dir("pressure-compaction-and-report");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "9router", "ds/deepseek-flash", "sesi-panjang")
        .unwrap();

    // Format pelaporan penutup (Butir 5)
    let line = format_turn_usage_summary_line(
        3,
        &Usage {
            input_tokens: 10_000,
            output_tokens: 500,
            cache_read_tokens: 7_500,
            cache_write_tokens: 0,
        },
    );
    assert!(line.contains("3 panggilan") && line.contains("75% cache") && line.contains("total 10500 token"));

    let mut ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    // Jendela model kecil (6.000 token -> ambang compaction 50% = 3.000 token) agar tekanan pasti memicu compaction!
    ctx.context_limit_tokens = 6_000;
    ctx.tool_budget.proactive_prune_tokens = 0;

    let mut msgs = vec![Message::text(Role::System, "Kamu Selena.")];
    for i in 0..24 {
        let u = Message::text(Role::User, format!("giliran-{i}: {}", "a".repeat(500)));
        let a = Message::text(Role::Assistant, format!("hasil-{i}: {}", "b".repeat(500)));
        let _ = store.save_message(&sid, &u);
        let _ = store.save_message(&sid, &a);
        msgs.push(u);
        msgs.push(a);
    }

    let prov = Arc::new(ScriptedProvider::new(
        "ds/deepseek-flash",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "lf1".into(),
                    name: "list_files".into(),
                    args: json!({}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 2_100,
                    output_tokens: 40,
                    cache_read_tokens: 1_000,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: "Tugas panjang tetap koheren dan tuntas.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 2_300,
                    output_tokens: 60,
                    cache_read_tokens: 1_800,
                    cache_write_tokens: 0,
                }),
            },
        ],
    ));

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(64);
    let collector = tokio::spawn(async move {
        let mut infos = Vec::new();
        while let Some(ev) = ui_rx.recv().await {
            if let UiEvent::Info(s) = ev {
                infos.push(s);
            }
        }
        infos
    });

    let reg = default_registry();
    let (ans, usage) = run_turn_counted_with_ui(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Tuntaskan tahap terakhir dengan rapi.",
        6,
        ui_tx,
    )
    .await
    .unwrap();
    let infos = collector.await.unwrap();

    assert!(ans.contains("koheren dan tuntas"));
    assert!(usage.is_some());
    assert!(
        infos.iter().any(|s| s.contains("compaction dua tahap dijalankan")),
        "tekanan konteks wajib memicu compaction: {infos:?}"
    );
    assert!(
        infos.iter().any(|s| s.contains("Pemakaian tugas: 2 panggilan") && s.contains("total 4500 token")),
        "penutup giliran wajib melaporkan total token + jumlah panggilan: {infos:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
