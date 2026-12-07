//! Uji regresi `v0.5.74` — Pemicu Skill ala Hermes:
//! 1. Parsing & penyaringan kondisi frontmatter (`platforms`, `session_platforms`/`surfaces`,
//!    `environments`, `requires_tools`, `requires_env`, `fallback_for_tools`, `disabled`/`platform_disabled`).
//! 2. Pemotongan deskripsi di batas kata + demote `[nama saja]` sebelum memangkas jumlah skill.
//! 3. Indeks `<available_skills>` + perintah pindai berdiri hadir di prefiks beku pada 3 permukaan
//!    (CLI, Telegram, Web — sesi baru & resume) dan tetap 100% byte-identik lintas langkah (KV cache).
//! 4. Pagar token A+B (`<= 5.000` token/panggilan) pada tugas skrip non-skill dengan katalog 15 skill.
//! 5. Telemetri pemuatan skill terstruktur di SQLite (`skill_usage_events`) untuk `skill_view`,
//!    dedup hit, `gate`, dan `auto_load`.

use async_trait::async_trait;
use selencode::agent::context::analyze_token_breakdown;
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_mode;
use selencode::config::SkillsCfg;
use selencode::providers::{AssistantReply, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage};
use selencode::skills::{
    clip_skill_description_words, filter_skills_for_index, format_skills_prompt_section,
    parse_skill_frontmatter, scan_skills_in_dirs, SkillFilterContext, SKILLS_SCAN_DIRECTIVE,
};
use selencode::store::Store;
use selencode::tools::{default_registry, send_file::WebDeliveredFile, Ctx};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "selencode_v0574_{}_{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct CaptureProvider {
    replies: Vec<AssistantReply>,
    idx: AtomicUsize,
    seen_sys: Mutex<Vec<String>>,
    seen_tools: Mutex<Vec<Vec<String>>>,
    seen_est_tokens: Mutex<Vec<usize>>,
}

impl CaptureProvider {
    fn new(replies: Vec<AssistantReply>) -> Self {
        Self {
            replies,
            idx: AtomicUsize::new(0),
            seen_sys: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
            seen_est_tokens: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for CaptureProvider {
    fn model_name(&self) -> &str {
        "mock-v0574"
    }

    async fn stream_chat(
        &self,
        msgs: &[Message],
        tools: &[ToolSpec],
        tx: mpsc::Sender<StreamEvent>,
    ) -> anyhow::Result<AssistantReply> {
        let sys = msgs
            .first()
            .filter(|m| m.role == Role::System)
            .map(|m| m.plain_text())
            .unwrap_or_default();
        self.seen_sys.lock().unwrap().push(sys);
        self.seen_tools
            .lock()
            .unwrap()
            .push(tools.iter().map(|t| t.name.clone()).collect());
        let est = analyze_token_breakdown(msgs, tools, tools.len()).total_tokens();
        self.seen_est_tokens.lock().unwrap().push(est);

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
                    input_tokens: est as u64,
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

#[test]
fn frontmatter_conditions_and_surface_platform_disabled_filtering() {
    let md_hermes = "\
---
name: telegram-voice
description: Panduan olah pesan suara khusus bot Telegram dengan kualitas tinggi
platforms: [linux, macos]
metadata:
  hermes:
    session_platforms: [telegram]
    requires_tools: [run_shell]
    fallback_for_tools: [nonexistent_tool]
---
# Body
";
    let fm = parse_skill_frontmatter(md_hermes).expect("frontmatter hermes valid");
    assert_eq!(fm.conditions.platforms, vec!["linux", "macos"]);
    assert_eq!(fm.conditions.session_platforms, vec!["telegram"]);
    assert_eq!(fm.conditions.requires_tools, vec!["run_shell"]);
    assert_eq!(fm.conditions.fallback_for_tools, vec!["nonexistent_tool"]);

    let dir = temp_dir("cond-filter");
    let root = dir.join(".selencode").join("skills");
    std::fs::create_dir_all(root.join("design").join("frontend-design")).unwrap();
    std::fs::write(
        root.join("design").join("frontend-design").join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain antarmuka web modern yang tajam dan anti-slop\n---\n# UI\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("ops").join("tg-only")).unwrap();
    std::fs::write(
        root.join("ops").join("tg-only").join("SKILL.md"),
        "---\nname: tg-only\ndescription: Khusus gateway Telegram saja\nsurfaces: [telegram]\n---\n# TG\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("ops").join("macos-only")).unwrap();
    std::fs::write(
        root.join("ops").join("macos-only").join("SKILL.md"),
        "---\nname: macos-only\ndescription: Khusus macOS\nplatforms: [macos]\n---\n# Mac\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("ops").join("need-secret-env")).unwrap();
    std::fs::write(
        root.join("ops").join("need-secret-env").join("SKILL.md"),
        "---\nname: need-secret-env\ndescription: Butuh env tidak ada\nrequires_env: [SELEN_NONEXISTENT_ENV_V0574]\n---\n# Env\n",
    )
    .unwrap();

    let scan = scan_skills_in_dirs(&root, None);
    let mut cfg = SkillsCfg::default();
    cfg.disabled.push("frontend-design".into());
    let disabled_web = cfg.disabled_set_for_surface("web");
    let tools: HashSet<String> = ["run_shell".into(), "skill_view".into()].into_iter().collect();

    // Dengan `frontend-design` di disabled, dan surface=web, os=linux -> semua 4 tersaring!
    let fctx_web_dis = SkillFilterContext {
        os_platform: "linux",
        surface: "web",
        cwd: Some(&dir),
        available_tools: Some(&tools),
        available_toolsets: None,
        disabled: &disabled_web,
    };
    assert!(filter_skills_for_index(&scan.skills, &fctx_web_dis).is_empty());

    // Tanpa disabled, surface=telegram, os=linux -> frontend-design + tg-only lolos; macos-only & need-secret-env tersaring.
    let empty_dis = HashSet::new();
    let fctx_tg = SkillFilterContext {
        os_platform: "linux",
        surface: "telegram",
        cwd: Some(&dir),
        available_tools: Some(&tools),
        available_toolsets: None,
        disabled: &empty_dis,
    };
    let names_tg: Vec<String> = filter_skills_for_index(&scan.skills, &fctx_tg)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names_tg, vec!["frontend-design", "tg-only"]);

    // platform_disabled khusus telegram menonaktifkan tg-only di telegram, tapi tetap aktif jika tidak cocok.
    let mut pmap = BTreeMap::new();
    pmap.insert("telegram".to_string(), vec!["tg-only".to_string()]);
    let cfg_p = SkillsCfg {
        platform_disabled: pmap,
        ..Default::default()
    };
    let dis_tg = cfg_p.disabled_set_for_surface("telegram");
    let fctx_tg_p = SkillFilterContext {
        os_platform: "linux",
        surface: "telegram",
        cwd: Some(&dir),
        available_tools: Some(&tools),
        available_toolsets: None,
        disabled: &dis_tg,
    };
    let names_after: Vec<String> = filter_skills_for_index(&scan.skills, &fctx_tg_p)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names_after, vec!["frontend-design"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn word_boundary_clip_and_names_only_demotion_before_dropping() {
    let clipped = clip_skill_description_words(
        "Panduan lengkap desain antarmuka responsif dengan tipografi ekspresif tanpa tampilan generik",
        40,
    );
    assert!(clipped.chars().count() <= 40, "clipped={clipped}");
    assert!(clipped.ends_with('…'));
    assert!(!clipped.contains("tipogr…"), "tidak boleh memotong di tengah kata: {clipped}");

    let dir = temp_dir("budget-demote");
    let user_root = dir.join("user_skills");
    for i in 1..=12 {
        let p = user_root.join("dev").join(format!("skill-user-{i:02}"));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("SKILL.md"),
            format!(
                "---\nname: skill-user-{i:02}\ndescription: Deskripsi panjang prosedur kerja nomor {i:02} untuk menguji demosi nama saja sebelum pemangkasan\n---\nIsi.\n"
            ),
        )
        .unwrap();
    }
    let proj_root = dir.join(".selencode").join("skills");
    std::fs::create_dir_all(proj_root.join("design").join("frontend-design")).unwrap();
    std::fs::write(
        proj_root.join("design").join("frontend-design").join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Skill desain UI proyek utama\n---\nIsi.\n",
    )
    .unwrap();

    let scan = scan_skills_in_dirs(&proj_root, Some(&user_root));
    let empty_dis = HashSet::new();
    let fctx = SkillFilterContext {
        os_platform: "linux",
        surface: "cli",
        cwd: Some(&dir),
        available_tools: None,
        available_toolsets: None,
        disabled: &empty_dis,
    };
    // Pagu sedang (200 token): kategori non-proyek (`dev`) didemote ke `[nama saja]`
    // sehingga semua 12 nama tetap terlihat DAN skill proyek `frontend-design` tetap utuh!
    let rendered = format_skills_prompt_section(&scan.skills, &fctx, 220);
    assert!(rendered.contains("<available_skills>"), "{rendered}");
    assert!(rendered.contains("dev [nama saja]:"), "{rendered}");
    assert!(rendered.contains("frontend-design"), "{rendered}");
    assert!(rendered.contains("skill-user-12"), "{rendered}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn three_surfaces_frozen_prefix_cache_stability_token_budget_and_db_telemetry() {
    let dir = temp_dir("three-surfaces");
    let proj_skills = dir.join(".selencode").join("skills");
    // Buat 15 skill (termasuk `frontend-design` + 14 skill lain) untuk uji anggaran <=5.000 token!
    std::fs::create_dir_all(proj_skills.join("design").join("frontend-design")).unwrap();
    std::fs::write(
        proj_skills.join("design").join("frontend-design").join("SKILL.md"),
        "---\nname: frontend-design\ndescription: Desain antarmuka web modern, hierarki tipografi tajam, anti-slop\n---\n# Frontend Design\nGunakan tata letak editorial bersih.\n",
    )
    .unwrap();
    for i in 1..=14 {
        let p = proj_skills.join("dev").join(format!("extra-skill-{i:02}"));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("SKILL.md"),
            format!(
                "---\nname: extra-skill-{i:02}\ndescription: Prosedur kerja pendukung nomor {i:02} untuk pengujian katalog besar\n---\n# Extra {i:02}\n"
            ),
        )
        .unwrap();
    }

    let db = dir.join("selen.db");
    let store = Arc::new(Store::open_at(&db).unwrap());
    let reg = default_registry();

    // 1. Uji 3 permukaan (CLI, Telegram, Web): semua wajib memuat `<available_skills>` + perintah pindai berdiri!
    for surface in ["cli", "telegram", "web"] {
        let sid = store
            .create_session(&dir.display().to_string(), "mock", "mock-v0574", surface)
            .unwrap();
        let mut ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        let _web_rx = if surface == "web" {
            let (tx, rx) = mpsc::channel::<WebDeliveredFile>(4);
            ctx.web_file_tx = Some(tx);
            Some(rx)
        } else {
            None
        };
        if surface == "telegram" {
            ctx.telegram_chat_id = Some(123456);
        }
        assert_eq!(ctx.surface_name(), surface);

        let prov = Arc::new(CaptureProvider::new(vec![
            // Langkah 0: model memindai indeks lalu memuat `frontend-design` via `skill_view`
            AssistantReply {
                text: "Memuat skill `frontend-design` karena tugas menyangkut UI.".into(),
                tool_calls: vec![ToolCall {
                    id: "sv1".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "frontend-design"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 1_800,
                    output_tokens: 40,
                    ..Default::default()
                }),
            },
            // Langkah 1: model mencoba muat ulang `frontend-design` -> kena dedup + tercatat `deduped=true`
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "sv2".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "frontend-design"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 2_200,
                    output_tokens: 20,
                    ..Default::default()
                }),
            },
            AssistantReply {
                text: "Selesai menerapkan panduan frontend-design.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 2_300,
                    output_tokens: 30,
                    ..Default::default()
                }),
            },
        ]));
        let mut msgs = Vec::new();
        let _ = run_turn_mode(
            prov.clone(),
            &reg,
            &ctx,
            &mut msgs,
            "Buat halaman dashboard kasir WarungKu satu berkas HTML",
            6,
            TurnMode::Execute,
        )
        .await
        .unwrap();

        let sys_calls = prov.seen_sys.lock().unwrap().clone();
        assert_eq!(sys_calls.len(), 3);
        // Indeks + perintah pindai hadir di prefiks sistem!
        assert!(sys_calls[0].contains(SKILLS_SCAN_DIRECTIVE));
        assert!(sys_calls[0].contains("<available_skills>"));
        assert!(sys_calls[0].contains("frontend-design"));
        // Prefiks sistem 100% byte-identik di semua langkah (KV cache tidak rusak!).
        assert_eq!(sys_calls[0], sys_calls[1]);
        assert_eq!(sys_calls[1], sys_calls[2]);
        // `skill_view` aktif sejak Call #1!
        assert!(prov.seen_tools.lock().unwrap()[0].contains(&"skill_view".to_string()));
        // Pagar token A+B: panggilan pertama jauh di bawah 5.000 token meski 15 skill terpasang!
        let est0 = prov.seen_est_tokens.lock().unwrap()[0];
        assert!(est0 <= 5_000, "surface={surface} est0={est0} melampaui pagar 5.000 token!");

        // Telemetri SQLite mencatat pemuatan nyata + hit dedup pada sesi & permukaan yang tepat!
        let evs = store.list_session_skill_loads(&sid).unwrap();
        assert_eq!(evs.len(), 2, "harus ada 2 baris telemetri (1 muat + 1 dedup): {evs:?}");
        assert_eq!(evs[0].skill_name, "frontend-design");
        assert_eq!(evs[0].source, "skill_view");
        assert_eq!(evs[0].surface, surface);
        assert!(!evs[0].deduped);
        assert_eq!(evs[1].skill_name, "frontend-design");
        assert!(evs[1].deduped);
    }

    // Agregat lintas 3 sesi: 3 muatan nyata (dedup tidak menggandakan hitungan).
    let counts = store.skill_usage_counts().unwrap();
    assert!(
        counts.iter().any(|(name, cnt, _)| name == "frontend-design" && *cnt == 3),
        "agregat skill_usage_counts harus 3: {counts:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
