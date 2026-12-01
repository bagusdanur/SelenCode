//! Tes integrasi regresi v0.5.48 — Retensi Skill Aktif & Disiplin Eksekusi Modular (pola Antigravity):
//! 1. Skill custom/domain (`ppt-master-builder`, ~6.000 char) yang dimuat via `skill_view(name)`
//!    tanpa `full=true` WAJIB mengembalikan isi utuh (palet warna, font, `LAYOUT_WIDE`, aturan desain).
//! 2. Selama giliran aktif masih berjalan (meski sudah melewati beberapa langkah `list_files`/`run_shell`),
//!    hasil `skill_view` skill custom TIDAK boleh dipangkas menjadi stub arsip agar model tidak
//!    "amnesia skill" dan prompt cache prefiks tetap 100% utuh.
//! 3. Setelah giliran baru dimulai (`i < current_turn_start_idx`), hasil `skill_view` dari giliran lama
//!    tetap diarsipkan ke stub agar sesi multi-giliran tetap hemat token.
//! 4. Skill metodologi bawaan panjang (`systematic-debugging`) tetap mempertahankan kontrak
//!    working-copy & arsip dini (v0.5.9–v0.5.13), dan pagu prompt awal `< 2.000` token tetap terjaga.

use async_trait::async_trait;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt,
    prune_old_skill_results_with_archive_protecting_turn,
};
use selencode::agent::r#loop::run_turn_counted;
use selencode::agent::plan::TurnMode;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::tools::skill::{is_compact_methodology_skill, SkillView};
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx, Tool};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0548_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_ppt_skill_markdown() -> String {
    let mut s = String::from(
        "---\n\
name: ppt-master-builder\n\
description: Creates clean editorial PowerPoint (.pptx) presentations.\n\
version: 1.0.0\n\
tags: [ppt, pptx, editorial]\n\
---\n\n\
# PPT Master Builder\n\n\
## 1. Design System\n\
- Slide size: LAYOUT_WIDE (13.333 x 7.5 in)\n\
- Warm Ivory Canvas: FAF9F6\n\
- Primary Accent (Deep Forest Green): 1B4332 & 2D6A4F\n\
- Secondary Accent (Warm Terracotta): B85D3B\n\
- Typography: Georgia (Bold titles) + Segoe UI (Body paragraphs)\n\n\
## 2. Detailed Guidelines\n",
    );
    // Pastikan panjangnya > 4.500 char (ambang working-copy lama) namun <= 12.000 char
    for i in 1..=70 {
        s.push_str(&format!(
            "- Aturan editorial #{i:02}: Jaga ruang napas, kontras warna 1B4332 di atas FAF9F6, dan paragraf natural.\n"
        ));
    }
    assert!(s.chars().count() > 5_000 && s.chars().count() < 11_000);
    s
}

#[tokio::test]
async fn custom_skill_returns_full_content_and_stays_intact_across_active_turn() {
    let dir = temp_dir("custom_retention");
    let skill_dir = dir.join(".selencode").join("skills").join("ppt-master-builder");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), sample_ppt_skill_markdown()).unwrap();
    std::fs::write(dir.join("notes.txt"), "materi opportunity cost").unwrap();

    assert!(!is_compact_methodology_skill("ppt-master-builder"));
    assert!(is_compact_methodology_skill("systematic-debugging"));

    // 1. skill_view(name) tanpa full=true untuk skill custom (~6.000 char) WAJIB utuh!
    let ctx = Ctx::new(dir.clone(), true);
    let view_out = SkillView
        .run(json!({"name": "ppt-master-builder"}), &ctx)
        .await
        .unwrap();
    assert!(view_out.contains("LAYOUT_WIDE"));
    assert!(view_out.contains("FAF9F6"));
    assert!(view_out.contains("1B4332"));
    assert!(view_out.contains("Georgia"));
    assert!(
        !view_out.contains("Salinan kerja ringkas"),
        "skill custom <= 12.000 char tidak boleh diringkas paksa: {}",
        &view_out[..view_out.len().min(300)]
    );

    // 2. Di dalam loop agent multi-langkah pada giliran aktif:
    //    Step 1: skill_view("ppt-master-builder")
    //    Step 2: list_files
    //    Step 3: read_file("notes.txt")
    //    Step 4: cek snapshot LLM -> isi penuh SKILL.md WAJIB MASIH ADA (belum jadi stub arsip!)
    struct RetentionCheckProv {
        step: AtomicUsize,
        seen_skill_on_step4: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl Provider for RetentionCheckProv {
        fn model_name(&self) -> &str {
            "mock-neon-v0548"
        }

        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let cur = self.step.fetch_add(1, Ordering::SeqCst);
            if cur == 3 {
                for m in msgs {
                    if m.role == Role::Tool {
                        for b in &m.content {
                            if let Block::ToolResult { id, content, .. } = b {
                                if id == "sv_ppt" {
                                    *self.seen_skill_on_step4.lock().unwrap() =
                                        Some(content.clone());
                                }
                            }
                        }
                    }
                }
            }
            let call = match cur {
                0 => Some(ToolCall {
                    id: "sv_ppt".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "ppt-master-builder"}),
                }),
                1 => Some(ToolCall {
                    id: "lf_1".into(),
                    name: "list_files".into(),
                    args: json!({}),
                }),
                2 => Some(ToolCall {
                    id: "rf_1".into(),
                    name: "read_file".into(),
                    args: json!({"path": "notes.txt"}),
                }),
                _ => None,
            };
            if let Some(tc) = call {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![tc],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 800,
                        output_tokens: 40,
                        ..Default::default()
                    }),
                })
            } else {
                Ok(AssistantReply {
                    text: "PPT selesai sesuai LAYOUT_WIDE, Georgia, dan palet FAF9F6/1B4332.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 900,
                        output_tokens: 50,
                        ..Default::default()
                    }),
                })
            }
        }
    }

    let seen4 = Arc::new(Mutex::new(None));
    let prov: Arc<dyn Provider> = Arc::new(RetentionCheckProv {
        step: AtomicUsize::new(0),
        seen_skill_on_step4: seen4.clone(),
    });
    let reg = default_registry();
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Buat PPT memakai skill ppt-master-builder",
        8,
    )
    .await
    .unwrap();
    assert!(ans.contains("LAYOUT_WIDE"));

    let skill_at_step4 = seen4
        .lock()
        .unwrap()
        .clone()
        .expect("hasil skill_view harus hadir di langkah 4");
    assert!(
        !skill_at_step4.contains("isi penuh terarsip:"),
        "skill custom di giliran aktif TIDAK boleh dihapus menjadi stub sebelum tugas selesai!"
    );
    assert!(skill_at_step4.contains("LAYOUT_WIDE"));
    assert!(skill_at_step4.contains("FAF9F6"));
    assert!(skill_at_step4.contains("1B4332"));
    assert!(skill_at_step4.contains("Georgia"));

    // 3. Setelah giliran BARU dimulai, skill dari giliran LAMA (`i < protect_from_idx`) boleh diarsipkan!
    let new_turn_start = msgs.len();
    msgs.push(Message::text(Role::User, "Pertanyaan lain di giliran kedua"));
    msgs.push(Message::text(Role::Assistant, "Siap"));
    let archive_dir = dir.join("archive");
    let pruned = prune_old_skill_results_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        2,
        Some(new_turn_start),
    );
    assert_eq!(
        pruned, 1,
        "skill dari giliran sebelumnya harus tetap bisa diarsipkan sesudah giliran baru dimulai"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0548() {
    let dir = temp_dir("lean_v0548");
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
    assert!(sys.contains("PATUHI PERSIS"));
    assert!(sys.contains("modul kecil"));
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo Dunia"),
    ];
    let bd = analyze_token_breakdown(&msgs, &simple_specs, all_specs.len());
    assert!(
        bd.total_tokens() < 2_000,
        "Prompt awal ramping wajib tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
