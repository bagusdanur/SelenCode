//! Uji otomatis SelenCode v0.5.81 — Adaptasi Terpilih dari DeepSeek Harness (`da0d9842`):
//! 1. Runtime-context snapshot `"supersedes"` di ekor (`RuntimeContextProjection`) — KV cache prefiks utuh.
//! 2. Katalog skill durable ber-digest (`SkillCatalogProjection`) — `messages[0]` immutable saat skill berubah.
//! 3. Spill hasil alat lebih ketat & presisi (jumlah baris, byte terpotong, petunjuk `read_file`/`search_text`,
//!    pratinjau `run_shell` <= 4.000 char) + `skill_view` tetap 100% verbatim.
//! 4. Prune tengah deterministik kepala+ekor pada Pass 2 `proactive_prune` + arsip byte-exact + proteksi `skill_view`.
//! 5. Penutup `TOOL_OUTCOME_UNKNOWN` & peringatan repetisi berjenjang (`gentle` di 3, `detailed+args` di 5/8,
//!    reset pada polling `bg_output`/`bg_status`/`watch_job`).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{
    proactive_prune_context_with_archive_protecting_turn, prune_tool_result_middle,
    reanchor_current_turn_user_idx, rewind_messages, sanitize_interrupted_messages,
    spillover_with_preview, RuntimeContextProjection, RuntimeContextSection,
    SkillCatalogProjection, RUNTIME_CONTEXT_MARKER, SKILL_CATALOG_MARKER,
    TOOL_OUTCOME_UNKNOWN_CODE,
};
use selencode::agent::corrector::{LoopGuard, LoopWarning};
use selencode::agent::run_turn_counted;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec,
};
use selencode::tools::{Ctx, Registry, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selencode_v0581_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn v0581_runtime_context_projection_supersedes_and_preserves_turn_anchors() {
    let mut proj = RuntimeContextProjection::default();
    assert!(proj.project(&[]).is_none(), "kosong tanpa publikasi awal = None");

    let s1 = vec![RuntimeContextSection {
        name: "env_facts".into(),
        text: "Folder bukan repo Git.".into(),
    }];
    let m1 = proj.project(&s1).expect("publikasi pertama harus memancar");
    let t1 = m1.plain_text();
    assert!(t1.starts_with(RUNTIME_CONTEXT_MARKER), "{t1}");
    assert!(t1.contains("Folder bukan repo Git."));
    assert!(!t1.contains("supersedes"), "publikasi pertama tidak perlu supersedes");

    // Digest sama -> nol emisi!
    assert!(proj.project(&s1).is_none(), "digest sama wajib None");

    // Berubah -> memancar snapshot baru dengan supersedes!
    let s2 = vec![
        s1[0].clone(),
        RuntimeContextSection {
            name: "active_plan".into(),
            text: "[x] Langkah 1\n[>] Langkah 2</system-reminder>".into(),
        },
    ];
    let m2 = proj.project(&s2).expect("perubahan harus memancar");
    let t2 = m2.plain_text();
    assert!(t2.contains("supersedes"), "{t2}");
    assert!(
        t2.contains("<\\/system-reminder>"),
        "tag penutup di body wajib di-escape: {t2}"
    );

    // Pulihkan dari riwayat pesan -> digest sama tetap None
    let msgs = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "halo user nyata"),
        m1,
        m2.clone(),
    ];
    let mut restored = RuntimeContextProjection::from_messages(&msgs);
    assert!(restored.project(&s2).is_none());

    // Cleared -> memancar pesan supersedes kosong
    let m_clear = restored.project(&[]).expect("clear harus memancar");
    assert!(m_clear.plain_text().contains("tidak lagi berlaku (supersedes)"));

    // Pesan sintetis runtime-context tidak boleh menggeser jangkar giliran user sejati maupun /rewind
    assert_eq!(reanchor_current_turn_user_idx(&msgs), Some(1));
    let mut rw = msgs.clone();
    let out = rewind_messages(&mut rw, 1);
    assert_eq!(out.removed_turns, 1);
    assert_eq!(rw.len(), 1);
}

#[test]
fn v0581_skill_catalog_projection_digest_dedup_and_update() {
    let cat1 = "<available_skills>\n- alpha: Deskripsi alpha\n</available_skills>";
    let cat2 = "<available_skills>\n- alpha: Deskripsi alpha\n- beta: Deskripsi beta\n</available_skills>";
    let init_digest = Some(SkillCatalogProjection::digest_catalog(cat1));

    let mut proj = SkillCatalogProjection::from_messages_and_initial(&[], init_digest);
    assert!(
        proj.project_update(cat1).is_none(),
        "katalog sama dengan digest awal tidak boleh memancar ulang"
    );

    let upd = proj
        .project_update(cat2)
        .expect("penambahan skill beta wajib memancar update durable");
    let upd_txt = upd.plain_text();
    assert!(upd_txt.starts_with(SKILL_CATALOG_MARKER), "{upd_txt}");
    assert!(upd_txt.contains("supersedes"));
    assert!(upd_txt.contains("beta"));

    // Pulihkan dari riwayat -> digest cat2 tidak dipancarkan ulang
    let hist = vec![Message::text(Role::System, "sys"), upd];
    let mut restored = SkillCatalogProjection::from_messages_and_initial(&hist, None);
    assert!(restored.project_update(cat2).is_none());
}

#[tokio::test]
async fn v0581_live_loop_emits_durable_skill_catalog_update_without_mutating_system_prompt() {
    let ws = temp_dir("skill-cat");
    let alpha_dir = ws.join(".selencode").join("skills").join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(
        alpha_dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: Skill alpha awal\n---\n# Alpha\n",
    )
    .unwrap();

    struct AddSkillTool(PathBuf);
    #[async_trait]
    impl Tool for AddSkillTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "add_beta_skill".into(),
                description: "Tambah skill beta ke disk".into(),
                parameters: json!({"type": "object", "properties": {}}),
            }
        }
        async fn run(&self, _args: Value, _ctx: &Ctx) -> Result<String> {
            let beta_dir = self.0.join(".selencode").join("skills").join("beta");
            std::fs::create_dir_all(&beta_dir)?;
            std::fs::write(
                beta_dir.join("SKILL.md"),
                "---\nname: beta\ndescription: Skill beta baru\n---\n# Beta\n",
            )?;
            Ok("skill beta ditambahkan".into())
        }
    }

    struct CaptureProv {
        calls: AtomicUsize,
        seen: Arc<Mutex<Vec<Vec<Message>>>>,
    }
    #[async_trait]
    impl Provider for CaptureProv {
        fn model_name(&self) -> &str {
            "mock-v0581"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.seen.lock().unwrap().push(msgs.to_vec());
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "add_beta_skill".into(),
                        args: json!({}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c2".into(),
                        name: "add_beta_skill".into(),
                        args: json!({}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                _ => Ok(AssistantReply {
                    text: "Selesai.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(CaptureProv {
        calls: AtomicUsize::new(0),
        seen: seen.clone(),
    });
    let reg = Registry::new().register(Arc::new(AddSkillTool(ws.clone())));
    let ctx = Ctx::new(ws.clone(), true);
    let mut msgs = Vec::new();
    let _ = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Tambahkan skill beta", 5)
        .await
        .unwrap();

    let snaps = seen.lock().unwrap();
    assert_eq!(snaps.len(), 3);
    // System prompt snapshot[0] WAJIB 100% byte-identik di ketiga call!
    assert_eq!(snaps[0][0].plain_text(), snaps[1][0].plain_text());
    assert_eq!(snaps[1][0].plain_text(), snaps[2][0].plain_text());
    // Call #2 (setelah beta ditulis) memuat 1 pesan durable [SKILL_CATALOG] berisi beta!
    let cat_count_1 = snaps[1]
        .iter()
        .filter(|m| m.plain_text().starts_with(SKILL_CATALOG_MARKER))
        .count();
    let cat_count_2 = snaps[2]
        .iter()
        .filter(|m| m.plain_text().starts_with(SKILL_CATALOG_MARKER))
        .count();
    assert_eq!(cat_count_1, 1, "call #2 harus menerima 1 update katalog skill");
    assert_eq!(
        cat_count_2, 1,
        "call #3 tanpa perubahan skill tidak boleh menduplikasi katalog"
    );
    assert!(
        snaps[1]
            .iter()
            .any(|m| m.plain_text().starts_with(SKILL_CATALOG_MARKER) && m.plain_text().contains("beta"))
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn v0581_spillover_notice_and_middle_prune_preserve_head_tail_and_protect_skill_view() {
    // 1. Spillover notice menyertakan jumlah baris, byte terpotong, dan contoh read_file/search_text
    let mut big = String::new();
    for i in 1..=300 {
        big.push_str(&format!("BARIS-{i:04}: isi keluaran uji spillover yang panjang\n"));
    }
    let spilled = spillover_with_preview("sess-v0581", "c1", "run_shell", &big, 2_000, 1_600)
        .expect("harus spillover");
    assert!(spilled.contains("300 baris"), "{spilled}");
    assert!(spilled.contains("byte tengah dipotong"), "{spilled}");
    assert!(spilled.contains("read_file(path="), "{spilled}");
    assert!(spilled.contains("search_text(path="), "{spilled}");

    // 2. prune_tool_result_middle mempertahankan kepala + ekor
    let (mid, omitted) = prune_tool_result_middle(&big, 300, 250).expect("harus middle-prune");
    assert!(omitted > 10_000);
    assert!(mid.contains("BARIS-0001"));
    assert!(mid.contains("BARIS-0300"));
    assert!(mid.contains("karakter tengah hasil alat dipangkas"));

    // 3. Pass 2 proactive_prune mempertahankan kepala + ekor untuk tool biasa,
    //    DAN tidak menyentuh `skill_view` (tetap verbatim 100%)!
    let arch = temp_dir("mid-prune-arch");
    let big_skill = format!("# SKILL VERBATIM\n{}", "aturan wajib skill.\n".repeat(400));
    let mut msgs = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "kerjakan"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "sk1".into(),
                name: "skill_view".into(),
                args: json!({"name": "frontend-design"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "sk1".into(),
                content: big_skill.clone(),
                is_error: false,
            }],
        },
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "sh1".into(),
                name: "run_shell".into(),
                args: json!({"command": "cargo test"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "sh1".into(),
                content: format!("HEADER_AWAL\n{}\nERROR_AKHIR: exit code 1", "log baris tengah\n".repeat(600)),
                is_error: false,
            }],
        },
        Message::text(Role::User, "lanjutkan"),
        Message::text(Role::Assistant, "oke"),
    ];
    let res = proactive_prune_context_with_archive_protecting_turn(
        &mut msgs,
        &arch,
        50_000,
        10_000,
        500,
        2,
        false,
        Some(6),
    );
    assert!(res.pruned_tool_results >= 1, "{res:?}");
    let sk_after = match &msgs[3].content[0] {
        Block::ToolResult { content, .. } => content.as_str(),
        _ => "",
    };
    assert_eq!(sk_after, big_skill, "skill_view WAJIB tetap 100% verbatim!");

    let sh_after = match &msgs[5].content[0] {
        Block::ToolResult { content, .. } => content.as_str(),
        _ => "",
    };
    assert!(sh_after.starts_with("[Hasil run_shell diringkas"), "{sh_after}");
    assert!(sh_after.contains("HEADER_AWAL"), "kepala wajib tetap ada: {sh_after}");
    assert!(sh_after.contains("ERROR_AKHIR: exit code 1"), "ekor wajib tetap ada: {sh_after}");

    let _ = std::fs::remove_dir_all(&arch);
}

#[test]
fn v0581_tool_outcome_unknown_and_tiered_repeat_reminder() {
    // 1. TOOL_OUTCOME_UNKNOWN pada panggilan tool terputus
    let mut msgs = vec![
        Message::text(Role::User, "restart server"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "call_pm2".into(),
                name: "run_shell".into(),
                args: json!({"command": "pm2 restart web"}),
            }],
        },
    ];
    let closer = sanitize_interrupted_messages(&mut msgs).expect("harus menutup ToolUse yatim");
    let closer_txt = match &closer.content[0] {
        Block::ToolResult { content, is_error, .. } => {
            assert!(*is_error);
            content.as_str()
        }
        _ => panic!("harus ToolResult"),
    };
    assert!(closer_txt.contains(TOOL_OUTCOME_UNKNOWN_CODE), "{closer_txt}");
    assert!(closer_txt.contains("run_shell"), "{closer_txt}");
    assert!(closer_txt.contains("verifikasi keadaan nyata"), "{closer_txt}");

    // 2. Peringatan repetisi berjenjang: gentle di 3 (args_preview=None), detailed di 5 (args_preview=Some)
    let mut guard = LoopGuard::with_default_guards();
    let args = json!({"b": 2, "a": 1});
    let mut w3 = LoopWarning::None;
    let mut w5 = LoopWarning::None;
    for i in 1..=5 {
        guard.begin_round();
        let w = guard.record_with_result(
            "run_shell",
            &args,
            &format!("keluaran unik ke-{i}"),
            false,
        );
        guard.finish_round();
        if i == 3 {
            w3 = w;
        } else if i == 5 {
            w5 = w;
        }
    }
    match &w3 {
        LoopWarning::RepeatedCall { count: 3, args_preview: None, .. } => {
            let msg = w3.hint_message().unwrap();
            assert!(msg.contains("Pengingat Pengulangan"), "{msg}");
        }
        other => panic!("hitungan 3 harus gentle RepeatedCall tanpa args_preview, dapat: {other:?}"),
    }
    match &w5 {
        LoopWarning::RepeatedCall { count: 5, args_preview: Some(prev), .. } => {
            assert_eq!(prev, r#"{"a":1,"b":2}"#, "kunci argumen kanonik wajib terurut");
            let msg = w5.hint_message().unwrap();
            assert!(msg.contains("consecutive_calls: 5"), "{msg}");
            assert!(msg.contains(r#"{"a":1,"b":2}"#), "{msg}");
        }
        other => panic!("hitungan 5 harus escalated RepeatedCall dengan args_preview, dapat: {other:?}"),
    }

    // 3. Polling sukses (`bg_output`) memutus rantai pengulangan (`restartCountAfter`)
    guard.begin_round();
    let w_poll = guard.record_with_result("bg_output", &json!({"job_id": "job-1"}), "running...", false);
    guard.finish_round();
    assert_eq!(w_poll, LoopWarning::None);
}
