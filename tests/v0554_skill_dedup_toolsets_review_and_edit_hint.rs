//! Tes integrasi regresi v0.5.54 (tindak lanjut temuan lanjutan `selen-termux.db`):
//! 1. Dedup `skill_view` & `read_file(".../skills/<name>/SKILL.md")` dalam giliran aktif agar skill
//!    yang sudah dimuat penuh tidak diulang 5-12x dan menghabiskan puluhan ribu karakter konteks.
//! 2. Aktivasi otomatis `tg_files` untuk frasa alami (`"Kirim kesini"`, `"kirim filenya dong"`,
//!    `"link downloadnya"`) dan `skills_view` saat prompt menyebut nama skill terpasang sebelum Call #1
//!    (menghindari cache bust `activate_toolset` di tengah giliran).
//! 3. Lewati Background Review pada giliran tidak tuntas (`OUTPUT_TRUNCATION_HEADER` / `[Respons model kosong]`)
//!    dengan `ReviewSkipReason::IncompleteTurn` (0 token LLM) + headroom Call #2 di bawah `MAX_REVIEW_CALL_INPUT_TOKENS`.
//! 4. Peningkatan `find_closest_lines` / `closest_window_hint` di `edit_file` (jangkar baris sekunder
//!    + fallback irisan token identifier unik) saat `old` tidak cocok agar model langsung menerima cuplikan
//!    baris bernomor segar dari disk.

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::{
    check_review_eligibility, estimate_review_request_tokens, is_last_turn_incomplete,
    run_background_review, ReviewSkipReason, MAX_REVIEW_CALL_INPUT_TOKENS,
};
use selencode::agent::{
    extract_skill_md_name_from_path, run_turn_counted, OUTPUT_TRUNCATION_HEADER,
};
use selencode::config::Config;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::skills::list_skills;
use selencode::store::Store;
use selencode::tools::file::{find_closest_lines, fuzzy_find_and_replace};
use selencode::tools::toolsets::{
    active_tool_specs, prompt_mentions_installed_skill, select_initial_toolsets,
    select_resume_initial_toolsets,
};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0554_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn active_turn_skill_dedup_blocks_duplicate_skill_view_and_skill_md_reads() {
    // 1. Verifikasi helper ekstraksi nama skill dari jalur SKILL.md (relatif, Windows, Termux).
    assert_eq!(
        extract_skill_md_name_from_path(".selencode/skills/ppt-master-builder/SKILL.md").as_deref(),
        Some("ppt-master-builder")
    );
    assert_eq!(
        extract_skill_md_name_from_path(
            "/data/data/com.termux/files/home/.selencode/skills/ppt-master-builder/SKILL.md"
        )
        .as_deref(),
        Some("ppt-master-builder")
    );
    assert_eq!(
        extract_skill_md_name_from_path(r".selencode\skills\dev\comic-auto\SKILL.md").as_deref(),
        Some("comic-auto")
    );
    assert_eq!(extract_skill_md_name_from_path("docs/SKILL.md"), None);
    assert_eq!(
        extract_skill_md_name_from_path(".selencode/skills/ppt-master-builder/references/theme.md"),
        None
    );

    // 2. Uji loop nyata: panggil skill_view -> skill_view(full=true) -> read_file(SKILL.md)
    //    dalam 1 giliran; pemanggilan ke-2 & ke-3 WAJIB di-short-circuit tanpa baca ulang!
    let ws = temp_dir("skill_dedup");
    let skill_dir = ws
        .join(".selencode")
        .join("skills")
        .join("ppt-master-builder");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_body = "---\n\
name: ppt-master-builder\n\
description: Pembuat presentasi PPTX profesional bergaya editorial\n\
version: 1.0.0\n\
tags: [pptx, slide, presentasi]\n\
---\n\
# PPT Master Builder\n\n\
## Aturan Desain Inti\n\
1. Gunakan palet warna utama #0F172A dan aksen #38BDF8 pada seluruh slide.\n\
2. Pastikan setiap slide memiliki rasio whitespace minimal 35% dan tipografi hierarkis.\n\
3. Verifikasi hasil akhir menggunakan script render PNG dan cek tumpang tindih teks.\n";
    std::fs::write(skill_dir.join("SKILL.md"), skill_body).unwrap();

    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "mock-model", "uji")
        .unwrap();

    struct DedupSkillProv {
        step: AtomicUsize,
    }

    #[async_trait]
    impl Provider for DedupSkillProv {
        fn model_name(&self) -> &str {
            "mock-model"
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
                        id: "sv1".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "ppt-master-builder"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "sv2".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "ppt-master-builder", "full": true}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                2 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "rf1".into(),
                        name: "read_file".into(),
                        args: json!({"path": ".selencode/skills/ppt-master-builder/SKILL.md"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                _ => Ok(AssistantReply {
                    text: "Selesai menerapkan panduan ppt-master-builder.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(DedupSkillProv {
        step: AtomicUsize::new(0),
    });
    let reg = default_registry();
    let ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs: Vec<Message> = Vec::new();

    let (out, _usage) = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Buatkan struktur slide memakai skill ppt-master-builder",
        8,
    )
    .await
    .unwrap();
    assert!(out.contains("Selesai"));

    // Ambil 3 hasil tool dari `msgs`: #1 utuh, #2 dan #3 WAJIB berupa stub singkat "sudah dimuat penuh".
    let tool_results: Vec<(String, String)> = msgs
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            Block::ToolResult { id, content, .. } => Some((id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    let r_sv1 = tool_results
        .iter()
        .find(|(id, _)| id == "sv1")
        .map(|(_, c)| c.as_str())
        .expect("sv1 harus ada");
    let r_sv2 = tool_results
        .iter()
        .find(|(id, _)| id == "sv2")
        .map(|(_, c)| c.as_str())
        .expect("sv2 harus ada");
    let r_rf1 = tool_results
        .iter()
        .find(|(id, _)| id == "rf1")
        .map(|(_, c)| c.as_str())
        .expect("rf1 harus ada");

    assert!(
        r_sv1.contains("Palet") || r_sv1.contains("#0F172A"),
        "muatan pertama wajib memuat isi asli skill: {r_sv1}"
    );
    assert!(
        r_sv2.contains("sudah dimuat penuh pada giliran aktif ini") && r_sv2.len() < 200,
        "skill_view ulangan wajib di-dedup menjadi stub singkat: {r_sv2}"
    );
    assert!(
        r_rf1.contains("sudah dimuat penuh pada giliran aktif ini") && r_rf1.len() < 220,
        "read_file SKILL.md ulangan wajib di-dedup menjadi stub singkat: {r_rf1}"
    );
}

#[test]
fn auto_activate_tg_files_and_matching_skills_view_before_call_1() {
    let ws = temp_dir("toolsets_auto");
    let skill_dir = ws
        .join(".selencode")
        .join("skills")
        .join("ppt-master-builder");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: ppt-master-builder\ndescription: Pembuat slide PPTX profesional\n---\n# PPT\n",
    )
    .unwrap();

    // 1. Frasa alami bahasa Indonesia & Inggris langsung menyalakan `tg_files` sebelum Call #1
    for prompt in [
        "Kirim kesini",
        "tolong kirim filenya dong",
        "kirim pptnya ke sini ya",
        "mana link downloadnya?",
        "please send here",
    ] {
        let initial = select_initial_toolsets(prompt, &ws, false, TurnMode::Execute);
        assert!(
            initial.contains("tg_files"),
            "select_initial_toolsets wajib aktifkan tg_files untuk: {prompt}"
        );
        let resumed = select_resume_initial_toolsets(prompt, &ws, false, TurnMode::Execute);
        assert!(
            resumed.contains("tg_files"),
            "select_resume_initial_toolsets wajib aktifkan tg_files untuk: {prompt}"
        );
    }

    // Prompt biasa tidak memicu tg_files.
    let plain = select_initial_toolsets("buat file hello.txt", &ws, false, TurnMode::Execute);
    assert!(!plain.contains("tg_files"));

    // 2. Deteksi skill terpasang lewat nama kebab-case atau frasa spasi 2 kata
    let installed = list_skills(&ws);
    assert!(installed.iter().any(|s| s.name == "ppt-master-builder"));
    assert!(prompt_mentions_installed_skill(
        "Pakai ppt-master-builder buat presentasi",
        &installed
    ));
    assert!(prompt_mentions_installed_skill(
        "Tolong pakai ppt master untuk slide ini",
        &installed
    ));
    assert!(!prompt_mentions_installed_skill(
        "lanjutkan tes unit modul parser",
        &installed
    ));
}

#[tokio::test]
async fn background_review_skips_incomplete_turns_and_preserves_call2_headroom() {
    let ws = temp_dir("review_guard");
    let store = Store::open_at(&ws.join("selen.db")).unwrap();
    let sid = store
        .create_session(&ws.to_string_lossy(), "router", "mock-model", "uji")
        .unwrap();
    let mut cfg = Config::empty();
    cfg.aux.review_model = Some("oc/deepseek-v4.1-flash-free".into());

    // 1. Giliran yang berakhir terpotong output token -> WAJIB dilewati (IncompleteTurn, 0 panggilan LLM).
    let truncated_msgs = vec![
        Message::text(Role::User, "Buatkan skrip panjang 15 slide"),
        Message::text(
            Role::Assistant,
            format!("{OUTPUT_TRUNCATION_HEADER} Generasi model mencapai batas max_output_tokens."),
        ),
    ];
    assert!(is_last_turn_incomplete(&truncated_msgs));
    assert_eq!(
        check_review_eligibility(&cfg, &store, &sid, &truncated_msgs),
        Err(ReviewSkipReason::IncompleteTurn)
    );

    // 2. Giliran yang berakhir [Respons model kosong] -> WAJIB dilewati juga.
    let empty_msgs = vec![
        Message::text(Role::User, "Koreksi: jangan pakai /tmp, pakai ~/out"),
        Message::text(Role::Assistant, "[Respons model kosong]"),
    ];
    assert!(is_last_turn_incomplete(&empty_msgs));
    assert_eq!(
        check_review_eligibility(&cfg, &store, &sid, &empty_msgs),
        Err(ReviewSkipReason::IncompleteTurn)
    );

    // 3. Sesi tuntas panjang -> Call #1 WAJIB menyisakan headroom memadai di bawah MAX_REVIEW_CALL_INPUT_TOKENS
    //    sehingga Call #2 tetap bisa berjalan tanpa mentok pagu token per panggilan!
    let mut long_msgs = vec![Message::text(
        Role::User,
        "Salah, mulai sekarang selalu simpan hasil build ke folder dist_release/ bukan tmp/.",
    )];
    for i in 0..18 {
        long_msgs.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: format!("t{i}"),
                name: "run_shell".into(),
                args: json!({"cmd": format!("echo step_{i}")}),
            }],
        });
        long_msgs.push(Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: format!("t{i}"),
                content: format!(
                    "exit code: 0\n{}",
                    "baris log keluaran build panjang yang memenuhi transkrip sesi ".repeat(25)
                ),
                is_error: false,
            }],
        });
    }
    long_msgs.push(Message::text(
        Role::Assistant,
        "Selesai! Semua keluaran kini disimpan rapi di dist_release/.",
    ));
    assert!(!is_last_turn_incomplete(&long_msgs));

    struct ReviewHeadroomProv {
        calls: AtomicUsize,
        seen_ests: Arc<Mutex<Vec<u64>>>,
    }

    #[async_trait]
    impl Provider for ReviewHeadroomProv {
        fn model_name(&self) -> &str {
            "oc/deepseek-v4.1-flash-free"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let est = estimate_review_request_tokens(msgs, tools);
            self.seen_ests.lock().unwrap().push(est);
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "r1".into(),
                        name: "skills_list".into(),
                        args: json!({}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: est,
                        output_tokens: 45,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    }),
                })
            } else {
                Ok(AssistantReply {
                    text: "TIDAK_BERUBAH: aturan proyek spesifik ini tidak perlu skill baru.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: est,
                        output_tokens: 30,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    }),
                })
            }
        }
    }

    let seen_ests = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(ReviewHeadroomProv {
        calls: AtomicUsize::new(0),
        seen_ests: seen_ests.clone(),
    });
    let _outcome = run_background_review(prov, &cfg, &store, &ws, &sid, &long_msgs, true)
        .await
        .unwrap();

    let ests = seen_ests.lock().unwrap().clone();
    assert_eq!(
        ests.len(),
        2,
        "Call #2 WAJIB sempat dieksekusi tanpa terhenti lebih awal karena Call #1 menghabiskan pagu: {ests:?}"
    );
    assert!(
        ests[0] <= MAX_REVIEW_CALL_INPUT_TOKENS - 1_500,
        "Call #1 wajib menyisakan minimal 1.500 token headroom di bawah {MAX_REVIEW_CALL_INPUT_TOKENS}, dapat {}",
        ests[0]
    );
    assert!(
        ests[1] <= MAX_REVIEW_CALL_INPUT_TOKENS,
        "Call #2 wajib tetap <= {MAX_REVIEW_CALL_INPUT_TOKENS}, dapat {}",
        ests[1]
    );
}

#[test]
fn edit_file_hint_recovers_with_secondary_anchor_and_identifier_overlap() {
    let source = "\
import os
from pptx import Presentation

PRIMARY_ACCENT_HEX = '#38BDF8'

def render_slide_banner(slide, title_text):
    box = slide.shapes.add_textbox(10, 20, 400, 80)
    box.text = f'{title_text} ({PRIMARY_ACCENT_HEX})'
    return box
";

    // 1. Baris pertama di `old` adalah komentar/braces generik yang tidak ada di berkas,
    //    sementara baris ke-2 memuat fungsi nyata dengan sedikit typo -> secondary anchor harus menemukannya!
    let bad_old_generic_first = "\
# komentar salah yang tidak pernah ada di file ini
def render_slide_banner(slide, heading_title):
    return None
";
    let hint1 = find_closest_lines(bad_old_generic_first, source, 2, 2)
        .expect("secondary anchor wajib menemukan baris render_slide_banner");
    assert!(
        hint1.contains("Maksudmu baris") && hint1.contains("render_slide_banner"),
        "{hint1}"
    );

    // 2. Blok terparafrase panjang (char_similarity <= 0.30 terhadap semua baris) namun berbagi
    //    identifier unik `PRIMARY_ACCENT_HEX` & `render_slide_banner` -> fallback irisan identifier
    //    wajib mengembalikan cuplikan bernomor segar!
    let paraphrased_old = "QUUX_Z999_ALPHA_0001_BETA_0002_GAMMA_0003_DELTA_0004_EPSILON_0005(PRIMARY_ACCENT_HEX, render_slide_banner, 999888777666555444333222111)";
    let hint2 = find_closest_lines(paraphrased_old, source, 2, 2)
        .expect("fallback identifier overlap wajib menemukan wilayah PRIMARY_ACCENT_HEX/render_slide_banner");
    assert!(
        hint2.contains("Maksudmu baris")
            && hint2.contains("PRIMARY_ACCENT_HEX")
            && hint2.contains("render_slide_banner"),
        "{hint2}"
    );

    // 3. `fuzzy_find_and_replace` menyertakan petunjuk bernomor segar pada pesan galatnya.
    let err = fuzzy_find_and_replace(source, paraphrased_old, "cfg = None", "slides.py")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("'old' tidak ditemukan di slides.py") && err.contains("Maksudmu baris"),
        "{err}"
    );

    // 4. Teks yang 100% tidak berhubungan (nol karakter & identifier sama) tetap mengembalikan None.
    assert!(find_closest_lines("QQQQQQ_888888_ZZZZZZ", source, 2, 2).is_none());
}

#[test]
fn lean_initial_prompt_stays_under_2000_tokens_v0554() {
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
        "regresi pagu token awal v0.5.54: {est} >= 2000"
    );
}
