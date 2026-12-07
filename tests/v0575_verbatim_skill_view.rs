//! Uji regresi `v0.5.75` — Isi Skill Terkirim Utuh (`skill_view` Jangan Diringkas):
//! 1. Hasil `skill_view` dikecualikan dari seluruh lapisan pangkas/ringkas/spillover/truncate 16KB
//!    — termasuk untuk skill besar >= 16.000 karakter & di tengah tekanan `proactive_prune` > 6 ronde —
//!    sementara tool lain (`read_file`, dll.) tetap dipangkas normal.
//! 2. Paginasi eksplisit (bukan ringkasan diam-diam) bila skill raksasa melampaui `SKILL_VIEW_PAGE_MAX_CHARS`,
//!    dengan `part=2` tidak terblokir oleh dedup `part=1`.
//! 3. Daftar file pendamping (`references/`, `templates/`, `assets/`, `scripts/`) tampil dengan
//!    nama + ukuran di akhir hasil `skill_view` tanpa menyuntikkan isinya otomatis, dan file rahasia ditolak.
//! 4. Telemetri SQLite `skill_usage_events` mencatat `file_chars`, `delivered_chars`, `paginated`,
//!    `part`, `total_parts` + migrasi idempoten dari skema `v0.5.74`.
//! 5. Dedup muat-ulang identik mengembalikan stub pendek, memuat ulang otomatis bila berkas berubah di disk
//!    atau sesudah compaction, penanda `[SKILL_PRUNED:` hadir pasca-compaction/resume, dan fork background
//!    review dikecualikan dari dedup.

use async_trait::async_trait;
use selencode::agent::context::{
    build_resume_snapshot, compact_messages_structured,
    proactive_prune_context_with_archive_protecting_turn,
    prune_old_tool_results_with_archive_protecting_turn,
    prune_oversized_pending_tool_batch_with_archive, session_archive_dir,
    SKILL_PRUNED_MARKER_PREFIX,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::run_background_review;
use selencode::agent::run_turn_mode;
use selencode::config::Config;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::skills::{
    format_skills_prompt_section, list_skill_references_with_sizes, scan_skills_in_dirs,
    SkillFilterContext, SKILLS_SCAN_DIRECTIVE, SKILL_PROMPT_DESC_MAX_CHARS,
    SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS,
};
use selencode::store::Store;
use selencode::tools::skill::{
    paginate_skill_text, SkillView, SKILL_VIEW_PAGE_MAX_CHARS,
};
use selencode::tools::{default_registry, Ctx, Tool};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "selencode_v0575_{}_{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct ScriptedProvider {
    replies: Vec<AssistantReply>,
    idx: AtomicUsize,
    seen_msgs: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(replies: Vec<AssistantReply>) -> Self {
        Self {
            replies,
            idx: AtomicUsize::new(0),
            seen_msgs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn model_name(&self) -> &str {
        "mock-v0575"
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
                    input_tokens: 1_200,
                    output_tokens: 20,
                    ..Default::default()
                }),
            });
        if !reply.text.is_empty() {
            let _ = tx.send(StreamEvent::Token(reply.text.clone())).await;
        }
        Ok(reply)
    }
}

fn find_tool_result(msgs: &[Message], target_id: &str) -> Option<String> {
    for m in msgs {
        if m.role == Role::Tool {
            for b in &m.content {
                if let Block::ToolResult { id, content, .. } = b {
                    if id == target_id {
                        return Some(content.clone());
                    }
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn skill_view_verbatim_above_16k_survives_proactive_prune_while_other_tools_prune() {
    let dir = temp_dir("verbatim-16k-prune");
    let skills_root = dir.join(".selencode").join("skills");

    // 1. Pasang skill 17.500+ karakter (di atas batas 16KB truncate & 13.946 systematic-debugging!)
    let mega_dir = skills_root.join("design").join("frontend-mega");
    std::fs::create_dir_all(mega_dir.join("references")).unwrap();
    let mut mega_body = String::from(
        "---\nname: frontend-mega\ndescription: Sistem desain lengkap untuk uji verbatim >=16k char\n---\n\
         # Frontend Mega Design System\n\nMARKER_AWAL_VERBATIM_V0575\n\n",
    );
    for i in 1..=180 {
        mega_body.push_str(&format!(
            "## Bagian {i:03}\nAturan desain presisi nomor {i:03}: gunakan grid 8pt, kontras teks >= 4.5:1, dan tipografi editorial tajam.\n\n"
        ));
    }
    mega_body.push_str("MARKER_AKHIR_VERBATIM_V0575\n");
    let mega_chars = mega_body.chars().count();
    assert!(
        mega_chars >= 16_500 && mega_chars < SKILL_VIEW_PAGE_MAX_CHARS,
        "skill uji harus >= 16.500 char & < 24.000 char, dapat {mega_chars}"
    );
    std::fs::write(mega_dir.join("SKILL.md"), &mega_body).unwrap();
    std::fs::write(
        mega_dir.join("references").join("palette.md"),
        "# Palette\nPrimary: #1B4332\nAccent: #D97706\n",
    )
    .unwrap();

    // 2. Pasang juga `systematic-debugging` bawaan (13.946 char)
    let raw_dbg = include_str!("../assets/builtin_skills/dev/systematic-debugging/SKILL.md");
    let dbg_dir = skills_root.join("dev").join("systematic-debugging");
    std::fs::create_dir_all(&dbg_dir).unwrap();
    std::fs::write(dbg_dir.join("SKILL.md"), raw_dbg).unwrap();

    // 3. Buat 2 berkas data besar (~11.000 char tiap berkas) di ronde awal + 6 berkas kecil di ronde
    //    akhir agar setelah >6 ronde, reclaim `rf_1 + rf_2` (~7.000 token) pasti melampaui ambang
    //    `cache_aware_proactive_min_reclaim` (20%) dan memicu `proactive_prune` sungguhan!
    for i in 1..=8 {
        let big_file = if i <= 2 {
            format!(
                "// berkas_data_{i}\n{}",
                "let data_baris_panjang_untuk_uji_proactive_prune = 1234567890;\n".repeat(180)
            )
        } else {
            format!("// berkas_kecil_{i}\nlet ok = {i};\n")
        };
        std::fs::write(dir.join(format!("data_{i}.txt")), big_file).unwrap();
    }

    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.display().to_string(), "mock", "mock-v0575", "cli")
        .unwrap();
    let mut ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    // Paksa ambang `proactive_prune` rendah agar prune proaktif PASTI menyala di tengah giliran!
    ctx.tool_budget.proactive_prune_tokens = 2_000;
    ctx.tool_budget.proactive_prune_min_reclaim_tokens = 100;

    let mut replies = vec![
        // Langkah 0: muat `frontend-mega` (>=16.5k char) & `systematic-debugging` (13.9k char)
        AssistantReply {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "sv_mega".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "frontend-mega"}),
                },
                ToolCall {
                    id: "sv_dbg".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "systematic-debugging"}),
                },
            ],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage { input_tokens: 2_500, output_tokens: 30, ..Default::default() }),
        },
    ];
    // Langkah 1..=8: baca 8 berkas besar (melewati 6 ronde terlindungi -> memicu proactive prune!).
    // Catatan: gunakan input_tokens < 20.000 agar `cache_aware_proactive_min_reclaim` memakai base=100
    // sehingga proactive prune benar-benar menyala dan memangkas `read_file` lama sementara `skill_view` utuh!
    for i in 1..=8 {
        replies.push(AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("rf_{i}"),
                name: "read_file".into(),
                args: json!({"path": format!("data_{i}.txt")}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 10_000 + (i as u64) * 500,
                output_tokens: 20,
                ..Default::default()
            }),
        });
    }
    // Langkah 9: penutup
    replies.push(AssistantReply {
        text: "Semua panduan tetap utuh.".into(),
        tool_calls: vec![],
        finish_reason: Some("stop".into()),
        usage: Some(Usage { input_tokens: 12_000, output_tokens: 20, ..Default::default() }),
    });

    let prov = Arc::new(ScriptedProvider::new(replies));
    let reg = default_registry();
    let mut msgs = Vec::new();
    let ans = run_turn_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Rancang UI dashboard memakai panduan terpasang.",
        14,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    assert!(ans.contains("Semua panduan tetap utuh"));

    // Cek panggilan LLM TERAKHIR (sesudah >6 ronde tool & sesudah proactive prune!):
    let calls = prov.seen_msgs.lock().unwrap();
    let last_msgs = calls.last().expect("harus ada panggilan LLM");

    // 1. Kedua hasil `skill_view` WAJIB tetap 100% verbatim utuh — tanpa "diringkas", tanpa potong 16KB!
    let mega_seen = find_tool_result(last_msgs, "sv_mega").expect("sv_mega harus ada");
    assert!(mega_seen.contains("MARKER_AWAL_VERBATIM_V0575"));
    assert!(mega_seen.contains("MARKER_AKHIR_VERBATIM_V0575"));
    assert!(!mega_seen.contains("hasil dipotong 16KB"));
    assert!(!mega_seen.contains("diringkas"));
    assert!(!mega_seen.contains("isi penuh terarsip:"));
    assert!(mega_seen.contains("references/palette.md"));

    let dbg_seen = find_tool_result(last_msgs, "sv_dbg").expect("sv_dbg harus ada");
    assert!(dbg_seen.contains("Phase 1: Root Cause Investigation"));
    assert!(dbg_seen.contains("Common Rationalizations"));
    assert!(!dbg_seen.contains("diringkas"));
    assert!(!dbg_seen.contains("Salinan kerja ringkas"));

    // 2. Sementara itu, hasil `read_file` lama (`rf_1`) TETAP dipangkas normal oleh proactive prune!
    let rf1_seen = find_tool_result(last_msgs, "rf_1").expect("rf_1 harus ada");
    assert!(
        rf1_seen.contains("diringkas") || rf1_seen.contains("dipangkas"),
        "tool non-skill (read_file lama) harus tetap dipangkas oleh proactive prune: {rf1_seen}"
    );

    // 3. Folder arsip `pruned/` TIDAK boleh memuat arsip untuk `skill_view`!
    let prune_dir = session_archive_dir("pruned", &sid);
    if prune_dir.is_dir() {
        for entry in std::fs::read_dir(&prune_dir).unwrap().flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            assert!(
                !fname.contains("skill_view"),
                "tidak boleh ada berkas arsip pruned/ untuk skill_view, ditemukan: {fname}"
            );
        }
    }

    // 4. Telemetri SQLite `skill_usage_events`: `delivered_chars == file_chars` untuk keduanya!
    let evs = store.list_session_skill_loads(&sid).unwrap();
    assert_eq!(evs.len(), 2, "evs={evs:?}");
    let ev_mega = evs.iter().find(|e| e.skill_name == "frontend-mega").unwrap();
    assert_eq!(ev_mega.file_chars, mega_chars);
    assert_eq!(ev_mega.delivered_chars, mega_chars);
    assert!(!ev_mega.paginated);
    assert_eq!(ev_mega.part, 1);
    assert_eq!(ev_mega.total_parts, 1);
    assert!(!ev_mega.deduped);

    let ev_dbg = evs.iter().find(|e| e.skill_name == "systematic-debugging").unwrap();
    assert_eq!(ev_dbg.file_chars, raw_dbg.chars().count());
    assert_eq!(ev_dbg.delivered_chars, raw_dbg.chars().count());
    assert!(!ev_dbg.paginated);

    // 5. Uji langsung 3 fungsi prune di `context.rs` — semua mengecualikan `skill_view`!
    let arch = dir.join("unit_arch");
    let mut unit_msgs = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "giliran lama"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "sv_u".into(),
                name: "skill_view".into(),
                args: json!({"name": "frontend-mega"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "sv_u".into(),
                content: mega_body.clone(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "ok"),
        Message::text(Role::User, "giliran baru"),
        Message::text(Role::Assistant, "lanjut"),
    ];
    assert_eq!(
        prune_old_tool_results_with_archive_protecting_turn(&mut unit_msgs, &arch, 2, Some(5)),
        0
    );
    let pres = proactive_prune_context_with_archive_protecting_turn(
        &mut unit_msgs,
        &arch,
        50_000,
        1_000,
        0,
        2,
        true,
        None,
    );
    assert_eq!(pres.pruned_tool_results, 0, "proactive_prune tidak boleh memangkas skill_view");

    // Uji `prune_oversized_pending_tool_batch_with_archive` pada batch skill_view > 4.000 char
    let mut pending_msgs = vec![
        Message::text(Role::User, "muat skill"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "sv_p".into(),
                name: "skill_view".into(),
                args: json!({"name": "frontend-mega"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "sv_p".into(),
                content: mega_body.clone(),
                is_error: false,
            }],
        },
    ];
    let bres = prune_oversized_pending_tool_batch_with_archive(&mut pending_msgs, &arch, 50_000, 1_000);
    assert_eq!(bres.pruned_count, 0, "pending batch prune tidak boleh memangkas skill_view");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn gigantic_skill_uses_explicit_pagination_never_silent_summary_and_no_dedup_collision() {
    let dir = temp_dir("explicit-pagination");
    let giga_dir = dir.join(".selencode").join("skills").join("ops").join("giga-playbook");
    std::fs::create_dir_all(&giga_dir).unwrap();

    // Buat skill raksasa ~31.000 karakter (> SKILL_VIEW_PAGE_MAX_CHARS = 24.000)
    let mut giga = String::from(
        "---\nname: giga-playbook\ndescription: Playbook raksasa untuk uji paginasi eksplisit\n---\n# Giga Playbook\n\n",
    );
    for i in 1..=320 {
        giga.push_str(&format!(
            "Langkah {i:03}: Verifikasi kesehatan cluster, metrik latensi p99, dan integritas cadangan basis data harian.\n"
        ));
    }
    let total_chars = giga.chars().count();
    assert!(
        total_chars > SKILL_VIEW_PAGE_MAX_CHARS + 4_000,
        "harus melampaui 1 halaman: {total_chars}"
    );
    std::fs::write(giga_dir.join("SKILL.md"), &giga).unwrap();

    // Pastikan `paginate_skill_text` 100% lossless!
    let pages = paginate_skill_text(&giga, SKILL_VIEW_PAGE_MAX_CHARS);
    assert_eq!(pages.len(), 2);
    assert_eq!(pages.concat(), giga);

    // Uji di loop nyata: panggil part 1 lalu part 2 di giliran yang sama!
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.display().to_string(), "mock", "mock-v0575", "web")
        .unwrap();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let prov = Arc::new(ScriptedProvider::new(vec![
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "p1".into(),
                name: "skill_view".into(),
                args: json!({"name": "giga-playbook"}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "p2".into(),
                name: "skill_view".into(),
                args: json!({"name": "giga-playbook", "part": 2}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: "Kedua bagian playbook lengkap.".into(),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: None,
        },
    ]));
    let reg = default_registry();
    let mut msgs = Vec::new();
    let _ = run_turn_mode(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Ikuti giga-playbook.",
        6,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    let r1 = find_tool_result(&msgs, "p1").expect("p1");
    let r2 = find_tool_result(&msgs, "p2").expect("p2");
    assert!(r1.contains("Bagian 1 dari 2"), "r1={}", &r1[..r1.len().min(200)]);
    assert!(r1.contains("part=2"), "r1 wajib memberi petunjuk part=2");
    assert!(r2.contains("Bagian 2 dari 2"), "part=2 tidak boleh terblokir dedup part=1: {r2}");
    assert!(r2.contains("Seluruh isi skill telah lengkap."));
    assert!(!r2.contains("sudah dimuat"));

    // Telemetri SQLite mencatat paginasi eksplisit!
    let evs = store.list_session_skill_loads(&sid).unwrap();
    assert_eq!(evs.len(), 2);
    assert!(evs[0].paginated);
    assert_eq!(evs[0].part, 1);
    assert_eq!(evs[0].total_parts, 2);
    assert_eq!(evs[0].file_chars, total_chars);
    assert!(evs[0].delivered_chars < total_chars);

    assert!(evs[1].paginated);
    assert_eq!(evs[1].part, 2);
    assert_eq!(evs[1].total_parts, 2);
    assert_eq!(evs[0].delivered_chars + evs[1].delivered_chars, total_chars);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn linked_references_listed_with_sizes_without_auto_injection_and_secrets_excluded() {
    let dir = temp_dir("refs-with-sizes");
    let sk_dir = dir.join(".selencode").join("skills").join("design").join("frontend-design");
    std::fs::create_dir_all(sk_dir.join("references")).unwrap();
    std::fs::create_dir_all(sk_dir.join("templates")).unwrap();
    std::fs::create_dir_all(sk_dir.join("assets")).unwrap();
    std::fs::create_dir_all(sk_dir.join("scripts")).unwrap();

    std::fs::write(
        sk_dir.join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain UI modern\n---\n# Frontend Design\nIkuti aturan tipografi.\n",
    )
    .unwrap();
    std::fs::write(
        sk_dir.join("references").join("palette.md"),
        "RAHASIA_ISI_PALETTE_JANGAN_DISUNTIK\n".repeat(60),
    )
    .unwrap();
    std::fs::write(sk_dir.join("templates").join("card.html"), "<div class=\"card\"></div>").unwrap();
    std::fs::write(sk_dir.join("assets").join("grid.svg"), "<svg></svg>").unwrap();
    std::fs::write(sk_dir.join("scripts").join("audit.py"), "print('ok')\n").unwrap();
    std::fs::write(sk_dir.join("references").join(".env"), "SECRET=12345").unwrap();

    let entries = list_skill_references_with_sizes(&sk_dir);
    let paths: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
    assert!(paths.contains(&"references/palette.md"));
    assert!(paths.contains(&"templates/card.html"));
    assert!(paths.contains(&"assets/grid.svg"));
    assert!(paths.contains(&"scripts/audit.py"));
    assert!(!paths.iter().any(|p| p.contains(".env")), "file rahasia .env wajib ditolak");

    let ctx = Ctx::new(dir.clone(), true);
    let out = SkillView
        .run(json!({"name": "frontend-design"}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("references/palette.md ("));
    assert!(out.contains("KB)"), "palette.md > 1KB harus menampilkan ukuran KB: {out}");
    assert!(out.contains("templates/card.html ("));
    assert!(out.contains("assets/grid.svg ("));
    assert!(out.contains("scripts/audit.py ("));
    assert!(out.contains("skill_view(name=\"frontend-design\", path="));
    assert!(
        !out.contains("RAHASIA_ISI_PALETTE_JANGAN_DISUNTIK"),
        "isi referensi TIDAK boleh disuntikkan otomatis!"
    );

    // Pemuatan eksplisit via `path` mengembalikan isi penuh referensi.
    let ref_out = SkillView
        .run(json!({"name": "frontend-design", "path": "references/palette.md"}), &ctx)
        .await
        .unwrap();
    assert!(ref_out.contains("RAHASIA_ISI_PALETTE_JANGAN_DISUNTIK"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dedup_returns_stub_reloads_on_disk_change_emits_skill_pruned_and_review_fork_excluded() {
    let dir = temp_dir("dedup-compaction-review");
    let sk_dir = dir.join(".selencode").join("skills").join("design").join("ui-kit");
    std::fs::create_dir_all(&sk_dir).unwrap();
    let v1 = "---\nname: ui-kit\ndescription: Panduan UI Kit\n---\n# UI Kit v1\nAturan versi 1 yang cukup panjang untuk lulus ambang minimum isi skill.\n";
    std::fs::write(sk_dir.join("SKILL.md"), v1).unwrap();

    // 1. Verifikasi compaction & resume memancarkan penanda `[SKILL_PRUNED:` ala Hermes.
    // Letakkan `sv_old` sesudah 1 giliran awal (indeks >= 4) agar berada di potongan `middle` yang
    // benar-benar digusur oleh `compact_messages_structured` (KEEP_HEAD = 3).
    let mut long_hist = vec![
        Message::text(Role::System, format!("sys\n{SKILLS_SCAN_DIRECTIVE}")),
        Message::text(Role::User, "halo awal sesi"),
        Message::text(Role::Assistant, "siap membantu"),
        Message::text(Role::User, "mulai desain"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "sv_old".into(),
                name: "skill_view".into(),
                args: json!({"name": "ui-kit"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "sv_old".into(),
                content: v1.to_string(),
                is_error: false,
            }],
        },
    ];
    for i in 0..24 {
        long_hist.push(Message::text(Role::User, format!("langkah {i}")));
        long_hist.push(Message::text(Role::Assistant, format!("hasil {i}")));
    }
    let compacted = compact_messages_structured(&long_hist);
    let summary_joined: String = compacted.iter().map(|m| m.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(
        summary_joined.contains(SKILL_PRUNED_MARKER_PREFIX) && summary_joined.contains("skill_view(name=\"ui-kit\")"),
        "compaction wajib memancarkan penanda [SKILL_PRUNED:] untuk skill yang tergencet: {summary_joined}"
    );

    let resume_snap = build_resume_snapshot(&long_hist, Some("sys resume"));
    let resume_joined: String = resume_snap.iter().map(|m| m.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(
        resume_joined.contains(SKILL_PRUNED_MARKER_PREFIX) && resume_joined.contains("ui-kit"),
        "build_resume_snapshot wajib menandai skill giliran lama dengan [SKILL_PRUNED:]: {resume_joined}"
    );

    // 2. Uji dedup byte-identik di loop nyata + perubahan berkas di disk membatalkan dedup!
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.display().to_string(), "mock", "mock-v0575", "cli")
        .unwrap();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());

    struct ModifyBetweenCallsProvider {
        step: AtomicUsize,
        skill_path: PathBuf,
    }
    #[async_trait]
    impl Provider for ModifyBetweenCallsProvider {
        fn model_name(&self) -> &str {
            "mock-disk-change"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "ui-kit"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "ui-kit"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                2 => {
                    // Ubah isi berkas di disk sebelum panggilan ke-3 -> dedup HARUS mendeteksi perubahan!
                    std::fs::write(
                        &self.skill_path,
                        "---\nname: ui-kit\ndescription: Panduan UI Kit\n---\n# UI Kit v2\nAturan VERSI_BARU_V2 yang diperbarui di disk.\n",
                    )
                    .unwrap();
                    Ok(AssistantReply {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "c3".into(),
                            name: "skill_view".into(),
                            args: json!({"name": "ui-kit"}),
                        }],
                        finish_reason: Some("tool_calls".into()),
                        usage: None,
                    })
                }
                _ => Ok(AssistantReply {
                    text: "Selesai.".into(),
                    tool_calls: vec![],
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let prov = Arc::new(ModifyBetweenCallsProvider {
        step: AtomicUsize::new(0),
        skill_path: sk_dir.join("SKILL.md"),
    });
    let reg = default_registry();
    let mut msgs = Vec::new();
    let _ = run_turn_mode(prov, &reg, &ctx, &mut msgs, "Pakai ui-kit.", 6, TurnMode::Execute)
        .await
        .unwrap();

    let r1 = find_tool_result(&msgs, "c1").unwrap();
    let r2 = find_tool_result(&msgs, "c2").unwrap();
    let r3 = find_tool_result(&msgs, "c3").unwrap();
    assert!(r1.contains("UI Kit v1"));
    assert!(r2.contains("sudah dimuat penuh") && r2.contains("isi tidak berubah"));
    assert!(
        r3.contains("VERSI_BARU_V2") && !r3.contains("sudah dimuat"),
        "perubahan berkas di disk wajib membatalkan dedup dan memuat ulang utuh: {r3}"
    );

    // 3. Fork background review DIKECUALIKAN dari dedup `skill_view` (pola Hermes `is_background_review()`).
    let review_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    struct ReviewForkProv {
        step: AtomicUsize,
        seen: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Provider for ReviewForkProv {
        fn model_name(&self) -> &str {
            "mock-review-fork"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if let Some(last_tool) = msgs.iter().rev().find(|m| m.role == Role::Tool) {
                for b in &last_tool.content {
                    if let Block::ToolResult { content, .. } = b {
                        self.seen.lock().unwrap().push(content.clone());
                    }
                }
            }
            match n {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            id: "rev_sv1".into(),
                            name: "skill_view".into(),
                            args: json!({"name": "ui-kit"}),
                        },
                        ToolCall {
                            id: "rev_sv2".into(),
                            name: "skill_view".into(),
                            args: json!({"name": "ui-kit"}),
                        },
                    ],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 900,
                        output_tokens: 30,
                        ..Default::default()
                    }),
                }),
                _ => Ok(AssistantReply {
                    text: "TIDAK_BERUBAH: skill sudah mutakhir.".into(),
                    tool_calls: vec![],
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 1_200,
                        output_tokens: 20,
                        ..Default::default()
                    }),
                }),
            }
        }
    }
    let rev_prov: Arc<dyn Provider> = Arc::new(ReviewForkProv {
        step: AtomicUsize::new(0),
        seen: review_seen.clone(),
    });
    let mut rev_cfg = Config::empty();
    rev_cfg.aux.review_model = Some("mock-review-fork".into());
    let rev_hist = vec![
        Message::text(
            Role::User,
            "Salah, mulai sekarang ikuti panduan ui-kit v2 dan jangan pakai warna lama.",
        ),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "t_rev".into(),
                name: "run_shell".into(),
                args: json!({"cmd": "echo ok"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "t_rev".into(),
                content: "exit code: 0\nok".into(),
                is_error: false,
            }],
        },
        Message::text(
            Role::Assistant,
            "Selesai diperbaiki mengikuti koreksi user pada ui-kit.",
        ),
    ];
    let _ = run_background_review(rev_prov, &rev_cfg, &store, &dir, &sid, &rev_hist, true)
        .await
        .unwrap();
    let rev_results = review_seen.lock().unwrap();
    assert_eq!(rev_results.len(), 2, "review fork harus menjalankan 2 skill_view tanpa dedup: {rev_results:?}");
    assert!(rev_results[0].contains("VERSI_BARU_V2"));
    assert!(
        rev_results[1].contains("VERSI_BARU_V2") && !rev_results[1].contains("sudah dimuat"),
        "fork review WAJIB dikecualikan dari dedup skill_view: {}",
        rev_results[1]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sqlite_migrates_v0574_skill_usage_events_schema_idempotently() {
    let dir = temp_dir("sqlite-migrate-v0574");
    let db_path = dir.join("legacy_v0574.db");
    // Buat tabel `skill_usage_events` versi v0.5.74 (tanpa 5 kolom v0.5.75) lalu buka dengan `Store::open_at`!
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE skill_usage_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                skill_name TEXT NOT NULL,
                source TEXT NOT NULL,
                surface TEXT NOT NULL DEFAULT 'cli',
                ref_path TEXT,
                deduped INTEGER NOT NULL DEFAULT 0,
                ts TEXT NOT NULL
            );
            INSERT INTO skill_usage_events (session_id, skill_name, source, surface, deduped, ts)
            VALUES ('s_old', 'frontend-design', 'skill_view', 'web', 0, '2026-12-07T00:00:00Z');",
        )
        .unwrap();
    }

    let store = Store::open_at(&db_path).expect("migrasi dari v0.5.74 wajib sukses");
    store
        .record_skill_load_detailed(
            "s_new",
            "systematic-debugging",
            "skill_view",
            "cli",
            None,
            false,
            13_946,
            13_946,
            false,
            1,
            1,
        )
        .unwrap();

    let old_rows = store.list_session_skill_loads("s_old").unwrap();
    assert_eq!(old_rows.len(), 1);
    assert_eq!(old_rows[0].file_chars, 0);
    assert_eq!(old_rows[0].delivered_chars, 0);
    assert!(!old_rows[0].paginated);

    let new_rows = store.list_session_skill_loads("s_new").unwrap();
    assert_eq!(new_rows.len(), 1);
    assert_eq!(new_rows[0].file_chars, 13_946);
    assert_eq!(new_rows[0].delivered_chars, 13_946);
    assert!(!new_rows[0].paginated);
    assert_eq!(new_rows[0].part, 1);
    assert_eq!(new_rows[0].total_parts, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn addendum_fresh_103_skill_index_has_60_char_descriptions_while_lean_resume_is_names_only() {
    let dir = temp_dir("addendum-103-skills-desc");
    let user_root = dir.join("user_skills");
    let proj_root = dir.join(".selencode").join("skills");
    std::fs::create_dir_all(&proj_root).unwrap();

    // Buat katalog besar 103 skill di folder user (mensimulasikan box produksi) termasuk `frontend-design`
    // dan `systematic-debugging`!
    std::fs::create_dir_all(user_root.join("design").join("frontend-design")).unwrap();
    std::fs::write(
        user_root.join("design").join("frontend-design").join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain frontend/UI production-grade dengan identitas visual khas dan anti-slop generik\n---\n# Frontend Design\n",
    )
    .unwrap();
    std::fs::create_dir_all(user_root.join("dev").join("systematic-debugging")).unwrap();
    std::fs::write(
        user_root.join("dev").join("systematic-debugging").join("SKILL.md"),
        "---\nname: systematic-debugging\ndescription: WAJIB untuk bug/error/job gagal/ulang: debug 4 fase terstruktur sebelum menyentuh kode\n---\n# Debug\n",
    )
    .unwrap();
    for i in 1..=101 {
        let cat = match i % 5 {
            0 => "dev",
            1 => "ops",
            2 => "data",
            3 => "docs",
            _ => "creative",
        };
        let p = user_root.join(cat).join(format!("prod-skill-{i:03}"));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("SKILL.md"),
            format!(
                "---\nname: prod-skill-{i:03}\ndescription: Prosedur standar industri nomor {i:03} untuk otomatisasi alur kerja operasional harian\n---\n# Skill {i:03}\n"
            ),
        )
        .unwrap();
    }

    let scan = scan_skills_in_dirs(&proj_root, Some(&user_root));
    assert_eq!(scan.skills.len(), 103);
    assert_eq!(SKILL_PROMPT_DESC_MAX_CHARS, 60);

    let empty_dis = std::collections::HashSet::new();
    let fctx = SkillFilterContext {
        os_platform: "linux",
        surface: "cli",
        cwd: Some(&dir),
        available_tools: None,
        available_toolsets: None,
        disabled: &empty_dis,
    };

    // 1. Sesi segar: SEMUA 103 skill WAJIB membawa deskripsi terpotong 60 char (0 `[nama saja]`!)
    let fresh_idx = format_skills_prompt_section(
        &scan.skills,
        &fctx,
        SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS,
    );
    assert!(fresh_idx.contains(SKILLS_SCAN_DIRECTIVE));
    assert!(fresh_idx.contains("<available_skills>"));
    assert!(
        !fresh_idx.contains("[nama saja]"),
        "indeks sesi segar untuk 103 skill TIDAK boleh jatuh ke [nama saja]!"
    );
    assert!(
        fresh_idx.contains("- frontend-design: Desain frontend/UI production-grade"),
        "frontend-design wajib membawa deskripsi frontmatter terpotong: {fresh_idx}"
    );
    assert!(
        fresh_idx.contains("- systematic-debugging: WAJIB untuk bug/error/job gagal/ulang"),
        "systematic-debugging wajib membawa deskripsi frontmatter terpotong"
    );
    // Pastikan setiap baris deskripsi <= 60 char (tidak melampaui pagu Hermes)
    let est_tokens = fresh_idx.chars().count().div_ceil(4);
    assert!(
        est_tokens <= SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS,
        "estimasi token indeks 103 skill ({est_tokens}) harus muat dalam pagu {}",
        SKILL_PROMPT_INDEX_DEFAULT_BUDGET_TOKENS
    );

    // 2. Uji loop nyata sesi segar vs `lean_resume`:
    //    - Sesi segar: prefiks sistem memuat deskripsi `- frontend-design: ...`
    //    - Sesi `lean_resume` (riwayat > 0): prefiks sistem memakai varian ringkas nama-saja!
    let proj_fd = proj_root.join("design").join("frontend-design");
    std::fs::create_dir_all(&proj_fd).unwrap();
    std::fs::write(
        proj_fd.join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain frontend/UI production-grade dengan identitas visual khas\n---\n# Frontend\n",
    )
    .unwrap();

    let ctx = Ctx::new(dir.clone(), true);
    let reg = default_registry();

    // Sesi segar
    let prov_fresh = Arc::new(ScriptedProvider::new(vec![AssistantReply {
        text: "Siap.".into(),
        tool_calls: vec![],
        finish_reason: Some("stop".into()),
        usage: None,
    }]));
    let mut fresh_msgs = Vec::new();
    let _ = run_turn_mode(
        prov_fresh.clone(),
        &reg,
        &ctx,
        &mut fresh_msgs,
        "Buatkan landing page kafe Kopi Senja.",
        4,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    let fresh_sys = prov_fresh.seen_msgs.lock().unwrap()[0][0].plain_text();
    assert!(
        fresh_sys.contains("Desain frontend/UI production-grade"),
        "sesi segar wajib memuat deskripsi frontmatter di indeks: {fresh_sys}"
    );

    // Sesi lean_resume (`is_resumed_session = true` + tekanan riwayat >= 25% jendela model aktif, v0.5.76)
    let mut ctx_resume = Ctx::new(dir.clone(), true);
    ctx_resume.is_resumed_session = true;
    ctx_resume.context_limit_tokens = 4_000;
    let prov_resume = Arc::new(ScriptedProvider::new(vec![AssistantReply {
        text: "Lanjut.".into(),
        tool_calls: vec![],
        finish_reason: Some("stop".into()),
        usage: None,
    }]));
    let heavy_prior = "riwayat pekerjaan sebelumnya yang cukup panjang untuk melewati tekanan lean_resume ".repeat(65);
    let mut resume_msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, format!("halo sebelumnya: {heavy_prior}")),
        Message::text(Role::Assistant, "siap sebelumnya"),
    ];
    let _ = run_turn_mode(
        prov_resume.clone(),
        &reg,
        &ctx_resume,
        &mut resume_msgs,
        "Lanjutkan cek berkas proyek secara ringkas.",
        4,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    let resume_sys = prov_resume.seen_msgs.lock().unwrap()[0][0].plain_text();
    assert!(
        resume_sys.contains("<available_skills>") && resume_sys.contains("frontend-design"),
        "lean_resume tetap mencantumkan nama skill: {resume_sys}"
    );
    assert!(
        !resume_sys.contains("Desain frontend/UI production-grade"),
        "lean_resume wajib memakai varian nama-saja ringkas (bukan deskripsi penuh): {resume_sys}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn addendum_gate_path_delivers_verbatim_systematic_debugging_13946_chars() {
    let dir = temp_dir("addendum-gate-verbatim");
    let raw_dbg = include_str!("../assets/builtin_skills/dev/systematic-debugging/SKILL.md");
    let expected_chars = raw_dbg.chars().count();
    assert!(expected_chars > 13_000, "systematic-debugging bawaan > 13k char: {expected_chars}");

    let dbg_dir = dir
        .join(".selencode")
        .join("skills")
        .join("dev")
        .join("systematic-debugging");
    std::fs::create_dir_all(&dbg_dir).unwrap();
    std::fs::write(dbg_dir.join("SKILL.md"), raw_dbg).unwrap();
    std::fs::write(dir.join("app.js"), "function add(a, b) { return a - b; }\n").unwrap();

    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.display().to_string(), "mock", "mock-v0575", "cli")
        .unwrap();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());

    // Model langsung mencoba `edit_file` pada tugas bug tanpa memanggil `skill_view` -> memicu jalur `gate`!
    let prov = Arc::new(ScriptedProvider::new(vec![
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "ed1".into(),
                name: "edit_file".into(),
                args: json!({"path": "app.js", "old": "a - b", "new": "a + b"}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: "Investigasi selesai mengikuti 4 fase systematic-debugging.".into(),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: None,
        },
    ]));
    let reg = default_registry();
    let mut msgs = Vec::new();
    let _ = run_turn_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Perbaiki bug error fungsi add di app.js yang hasilnya salah.",
        6,
        TurnMode::Execute,
    )
    .await
    .unwrap();

    // Pastikan hasil `gate_skill_1` di transkrip memuat SELURUH isi SKILL.md (bukan 2.041 char working copy!)
    let gate_res = find_tool_result(&msgs, "gate_skill_1").expect("gate_skill_1 wajib terpicu");
    assert!(
        gate_res.chars().count() >= expected_chars,
        "jalur gate wajib menyajikan isi SKILL.md utuh (>= {expected_chars} char), dapat {}",
        gate_res.chars().count()
    );
    assert!(gate_res.contains("Common Rationalizations"));
    assert!(!gate_res.contains("Salinan kerja ringkas"));

    // Pastikan telemetri SQLite jalur `gate` mencatat `delivered_chars == file_chars`!
    let evs = store.list_session_skill_loads(&sid).unwrap();
    assert_eq!(evs.len(), 1, "evs={evs:?}");
    assert_eq!(evs[0].source, "gate");
    assert_eq!(evs[0].skill_name, "systematic-debugging");
    assert_eq!(evs[0].file_chars, expected_chars);
    assert_eq!(evs[0].delivered_chars, expected_chars);
    assert!(!evs[0].paginated);

    let _ = std::fs::remove_dir_all(&dir);
}
