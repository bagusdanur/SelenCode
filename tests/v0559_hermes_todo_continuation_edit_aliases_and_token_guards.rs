//! Uji regresi & penerimaan v0.5.59 — Adaptasi Hermes Todo/Plan Continuity + 4 Perbaikan Audit Termux #2:
//! 1. Adaptasi Hermes `TodoStore` persistence: hidrasi `plan_state` lintas giliran/restart dari riwayat
//!    `update_plan` (termasuk alias Hermes `content` & `completed`), kontinuitas `"Lanjutkan"` & `"Sampai mana"`.
//! 2. `edit_file` mendukung alias `old_text`/`new_text`, `old_string`/`new_string`, `old_str`/`new_str`
//!    (top-level maupun di dalam `edits[]`) tanpa kegagalan berulang.
//! 3. `lean_resume` pada perintah lanjutan (`"Lanjutkan"`) melindungi hasil bacaan (`protect_resume_reads`)
//!    agar tidak terjadi sawtooth pruning & pemborosan ulang `read_file`.
//! 4. Disiplin ukuran `changed_files_section`: nol suntikan pada giliran pengiriman murni (`"Mana kirim kesini"`),
//!    pagu ketat 2.000 char pada `status_only_turn` (`"Sampai mana"`), dan pagu 6.000 char pada `lean_resume`.
//! 5. Kalibrasi overhead gateway `nous/*` & `oc/*` (`1_800` token) pada `provider_base_overhead_tokens`.
//! 6. `Cache-Control: no-cache, no-store, must-revalidate` pada respons HTML Web UI (`HttpResponse::ok_html`).
//! 7. Prompt awal sesi baru tetap super-ramping `< 2.000` token (0 pemborosan token tambahan).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::provider_base_overhead_tokens;
use selencode::agent::{
    hydrate_plan_state_from_messages, is_continuation_prompt, is_pure_delivery_prompt,
    run_turn_counted,
};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::file::{EditFile, ReadFile};
use selencode::tools::plan::{PlanStep, UpdatePlan};
use selencode::tools::toolsets::{active_tool_specs_for_turn, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx, Tool};
use selencode::web::http::HttpResponse;
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0559_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn msg_text(m: &Message) -> String {
    m.content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// =========================================================================
// 1. edit_file parameter aliases (Bug #1 selen-termux_(2).db)
// =========================================================================

#[tokio::test]
async fn v0559_edit_file_accepts_old_text_old_string_and_edits_aliases() {
    let dir = temp_dir("edit-aliases");
    let f = dir.join("content.js");
    std::fs::write(&f, "const a = 1;\nconst b = 2;\nconst c = 3;\n").unwrap();
    let ctx = Ctx::new(dir.clone(), true);

    // Alias top-level: old_text / new_text (persis pola solar-mini4 di selen-termux_(2).db)
    let r1 = EditFile
        .run(
            json!({
                "path": "content.js",
                "old_text": "const a = 1;",
                "new_text": "const a = 10;"
            }),
            &ctx,
        )
        .await
        .expect("old_text/new_text wajib diterima");
    assert!(r1.contains("content.js"));

    // Alias top-level: old_string / new_string
    let r2 = EditFile
        .run(
            json!({
                "path": "content.js",
                "old_string": "const b = 2;",
                "new_string": "const b = 20;"
            }),
            &ctx,
        )
        .await
        .expect("old_string/new_string wajib diterima");
    assert!(r2.contains("content.js"));

    // Alias di dalam batch `edits[]`: old_str / new_str
    let r3 = EditFile
        .run(
            json!({
                "path": "content.js",
                "edits": [
                    {"old_str": "const c = 3;", "new_str": "const c = 30;"}
                ]
            }),
            &ctx,
        )
        .await
        .expect("edits[] dengan old_str/new_str wajib diterima");
    assert!(r3.contains("content.js"));

    let final_txt = std::fs::read_to_string(&f).unwrap();
    assert_eq!(final_txt, "const a = 10;\nconst b = 20;\nconst c = 30;\n");
}

// =========================================================================
// 2. Hermes Todo/Plan Persistence & Continuation Continuity ("Lanjutkan" & "Sampai mana")
// =========================================================================

#[tokio::test]
async fn v0559_hermes_plan_hydrates_across_turns_and_guides_lanjutkan_and_sampai_mana() {
    assert!(is_continuation_prompt("Lanjutkan"));
    assert!(is_continuation_prompt("lanjutkan!"));
    assert!(is_continuation_prompt("kerjakan"));
    assert!(is_continuation_prompt("Continue please"));
    assert!(is_continuation_prompt("lanjutkan perbaiki slide 5"));
    assert!(!is_continuation_prompt("Sampai mana?"));
    assert!(!is_continuation_prompt("Ringkas berkas README.md"));
    assert!(!is_continuation_prompt("Tolong cek catatan KODE-RESUME-991"));
    assert!(!is_continuation_prompt("Baca resume.pdf"));

    let dir = temp_dir("hermes-plan");
    let ctx_plan = Ctx::new(dir.clone(), true);

    // Pastikan `update_plan` juga menerima alias Hermes `content` dan `completed`
    let rendered = UpdatePlan
        .run(
            json!({
                "steps": [
                    {"content": "Buat slide 1-5", "status": "completed"},
                    {"text": "Audit layout slide 6-10", "status": "in_progress"},
                    {"text": "Ekspor PPTX dan kirim ke chat", "status": "pending"}
                ]
            }),
            &ctx_plan,
        )
        .await
        .expect("alias Hermes content & completed wajib didukung");
    assert!(rendered.contains("[x] Buat slide 1-5"));
    assert!(rendered.contains("[>] Audit layout slide 6-10"));
    assert!(rendered.contains("[ ] Ekspor PPTX dan kirim ke chat"));

    // Simulasikan riwayat tersimpan di SQLite (tanpa plan_state di memori Ctx baru!)
    let history = vec![
        Message::text(Role::System, "sys awal"),
        Message::text(Role::User, "Buatkan presentasi 10 slide"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "p1".into(),
                name: "update_plan".into(),
                args: json!({
                    "steps": [
                        {"text": "Buat slide 1-5", "status": "done"},
                        {"text": "Audit layout slide 6-10", "status": "in_progress"},
                        {"text": "Ekspor PPTX dan kirim ke chat", "status": "pending"}
                    ]
                }),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "p1".into(),
                content: "Rencana:\n[x] Buat slide 1-5\n[>] Audit layout slide 6-10\n[ ] Ekspor PPTX dan kirim ke chat".into(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "Slide 1-5 sudah selesai."),
    ];

    let hydrated = hydrate_plan_state_from_messages(&history);
    assert_eq!(hydrated.len(), 3);
    assert_eq!(
        hydrated[0],
        PlanStep {
            text: "Buat slide 1-5".into(),
            status: "done".into()
        }
    );
    assert_eq!(hydrated[1].status, "in_progress");
    assert_eq!(hydrated[2].status, "pending");

    struct CaptureSysAndTools {
        seen_sys: Arc<Mutex<Vec<String>>>,
        seen_tools: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Provider for CaptureSysAndTools {
        fn model_name(&self) -> &str {
            "mock-v0559"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            *self.seen_sys.lock().unwrap() = msgs
                .iter()
                .filter(|m| m.role == Role::System)
                .map(msg_text)
                .collect();
            *self.seen_tools.lock().unwrap() = tools.iter().map(|t| t.name.clone()).collect();
            Ok(AssistantReply {
                text: "Melanjutkan tahap [>] Audit layout slide 6-10.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 100,
                    output_tokens: 15,
                    ..Default::default()
                }),
            })
        }
    }

    let reg = default_registry();

    // A) Giliran "Lanjutkan" dengan Ctx BARU (plan_state kosong -> wajib terhidrasi + update_plan aktif!)
    let seen_sys_cont = Arc::new(Mutex::new(Vec::new()));
    let seen_tools_cont = Arc::new(Mutex::new(Vec::new()));
    let prov_cont: Arc<dyn Provider> = Arc::new(CaptureSysAndTools {
        seen_sys: seen_sys_cont.clone(),
        seen_tools: seen_tools_cont.clone(),
    });
    let ctx_fresh = Ctx::new(dir.clone(), true).with_resumed_session(true);
    assert!(ctx_fresh.plan_state.lock().unwrap().is_empty());
    let mut msgs_cont = history.clone();
    let _ = run_turn_counted(prov_cont, &reg, &ctx_fresh, &mut msgs_cont, "Lanjutkan", 3)
        .await
        .unwrap();

    assert_eq!(
        ctx_fresh.plan_state.lock().unwrap().len(),
        3,
        "ctx.plan_state wajib terhidrasi otomatis dari riwayat update_plan"
    );
    let sys_cont = seen_sys_cont.lock().unwrap().join("\n");
    assert!(
        sys_cont.contains("Rencana Tahap Aktif")
            && sys_cont.contains("Progres rencana: 1/3 tahap selesai")
            && sys_cont.contains("[>] Audit layout slide 6-10")
            && sys_cont.contains("[LANJUTKAN DARI TODO]"),
        "giliran Lanjutkan wajib menerima todo aktif terhidrasi + direktif lanjut: {sys_cont}"
    );
    assert!(
        seen_tools_cont
            .lock()
            .unwrap()
            .iter()
            .any(|t| t == "update_plan"),
        "tool update_plan wajib aktif di Call #1 saat Lanjutkan"
    );

    // B) Giliran "Sampai mana" dengan Ctx BARU -> todo aktif ikut terhidrasi agar jawaban akurat!
    let seen_sys_status = Arc::new(Mutex::new(Vec::new()));
    let seen_tools_status = Arc::new(Mutex::new(Vec::new()));
    let prov_status: Arc<dyn Provider> = Arc::new(CaptureSysAndTools {
        seen_sys: seen_sys_status.clone(),
        seen_tools: seen_tools_status.clone(),
    });
    let ctx_status = Ctx::new(dir.clone(), true).with_resumed_session(true);
    let mut msgs_status = history.clone();
    let _ = run_turn_counted(
        prov_status,
        &reg,
        &ctx_status,
        &mut msgs_status,
        "Sampai mana",
        3,
    )
    .await
    .unwrap();
    let sys_status = seen_sys_status.lock().unwrap().join("\n");
    assert!(
        sys_status.contains("Rencana Tahap Aktif")
            && sys_status.contains("Progres rencana: 1/3 tahap selesai")
            && sys_status.contains("[>] Audit layout slide 6-10"),
        "giliran Sampai mana wajib melihat progres todo aktif terhidrasi: {sys_status}"
    );
}

// =========================================================================
// 3. lean_resume on "Lanjutkan" protects read_file outputs from sawtooth prune (Bug #2)
// =========================================================================

#[tokio::test]
async fn v0559_lean_resume_lanjutkan_protects_reads_from_sawtooth_prune() {
    let dir = temp_dir("resume-protect");
    let big_file = "const line = 'konten-penting-slide';\n".repeat(120);
    std::fs::write(dir.join("content_a.js"), &big_file).unwrap();
    std::fs::write(dir.join("content_b.js"), &big_file).unwrap();

    struct MultiReadContinuationProv {
        calls: AtomicUsize,
        saw_pruned_content_a: Arc<Mutex<bool>>,
    }
    #[async_trait]
    impl Provider for MultiReadContinuationProv {
        fn model_name(&self) -> &str {
            "mock-v0559-resume"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "r1".into(),
                        name: "read_file".into(),
                        args: json!({"path": "content_a.js"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                });
            }
            if n == 1 {
                return Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "r2".into(),
                        name: "read_file".into(),
                        args: json!({"path": "content_b.js"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                });
            }
            // Pada Call #3 (step == 2), hasil `read_file` content_a.js dari step 0 WAJIB masih utuh
            // (tidak dipangkas oleh `pruned_resume_readonly`!).
            for m in msgs {
                for b in &m.content {
                    if let Block::ToolResult { id, content, .. } = b {
                        if id == "r1" && !content.contains("konten-penting-slide") {
                            *self.saw_pruned_content_a.lock().unwrap() = true;
                        }
                    }
                }
            }
            Ok(AssistantReply {
                text: "Kedua berkas tetap utuh di konteks.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }

    let saw_pruned = Arc::new(Mutex::new(false));
    let prov: Arc<dyn Provider> = Arc::new(MultiReadContinuationProv {
        calls: AtomicUsize::new(0),
        saw_pruned_content_a: saw_pruned.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true).with_resumed_session(true);
    let mut msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Mulai bangun presentasi"),
        Message::text(Role::Assistant, "Sudah dibuat content_a.js dan content_b.js."),
    ];
    let _ = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Lanjutkan", 5)
        .await
        .unwrap();
    assert!(
        !*saw_pruned.lock().unwrap(),
        "hasil read_file di giliran Lanjutkan (lean_resume) dilarang dipangkas sliding prune di step 2!"
    );
}

// =========================================================================
// 4. changed_files_section token guard on "Mana kirim kesini" & "Sampai mana" (Bug #3)
// =========================================================================

#[tokio::test]
async fn v0559_changed_files_section_is_skipped_on_delivery_and_tightly_capped_on_status() {
    assert!(is_pure_delivery_prompt("Mana kirim kesini"));
    assert!(is_pure_delivery_prompt("kirim filenya"));
    assert!(!is_pure_delivery_prompt("Edit slide 3 lalu kirim kesini"));

    let dir = temp_dir("changed-guard");
    for name in ["a.js", "b.js", "c.js", "d.js"] {
        std::fs::write(dir.join(name), "awal").unwrap();
    }
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-v0559", "Guard")
        .unwrap();
    {
        let ctx1 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
        for name in ["a.js", "b.js", "c.js", "d.js"] {
            let _ = ReadFile.run(json!({"path": name}), &ctx1).await.unwrap();
        }
    }
    // Ubah keempat berkas menjadi 8 KB masing-masing (total 32 KB seperti selen-termux_(2).db!)
    let big = "X".repeat(8_000);
    for name in ["a.js", "b.js", "c.js", "d.js"] {
        std::fs::write(dir.join(name), &big).unwrap();
    }

    struct CaptureSnapProv {
        snaps: Arc<Mutex<Vec<Vec<Message>>>>,
    }
    #[async_trait]
    impl Provider for CaptureSnapProv {
        fn model_name(&self) -> &str {
            "mock-v0559-guard"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.snaps.lock().unwrap().push(msgs.to_vec());
            Ok(AssistantReply {
                text: "OK".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }

    let reg = default_registry();
    let base_history = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "Baca semua berkas"),
        Message::text(Role::Assistant, "Sudah dibaca."),
    ];

    // A) Pure delivery ("Mana kirim kesini") -> 0 suntikan berkas berubah!
    let snaps_del = Arc::new(Mutex::new(Vec::new()));
    let prov_del: Arc<dyn Provider> = Arc::new(CaptureSnapProv {
        snaps: snaps_del.clone(),
    });
    let ctx_del = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs_del = base_history.clone();
    let _ = run_turn_counted(
        prov_del,
        &reg,
        &ctx_del,
        &mut msgs_del,
        "Mana kirim kesini",
        3,
    )
    .await
    .unwrap();
    let sys_del: String = snaps_del.lock().unwrap()[0]
        .iter()
        .filter(|m| m.role == Role::System || msg_text(m).contains("[RUNTIME_CONTEXT"))
        .map(msg_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !sys_del.contains("Perubahan Berkas Sejak Terakhir Dibaca"),
        "giliran kirim file murni dilarang menyuntikkan berkas kode 32KB ke System Prompt: len={}",
        sys_del.len()
    );

    // B) Status-only ("Sampai mana") -> pagu ketat 2.000 char (tidak lagi meledak +8.000 token!)
    let snaps_st = Arc::new(Mutex::new(Vec::new()));
    let prov_st: Arc<dyn Provider> = Arc::new(CaptureSnapProv {
        snaps: snaps_st.clone(),
    });
    let ctx_st = Ctx::new(dir.clone(), true)
        .with_resumed_session(true)
        .with_store(store.clone(), sid.clone());
    let mut msgs_st = base_history.clone();
    let _ = run_turn_counted(prov_st, &reg, &ctx_st, &mut msgs_st, "Sampai mana", 3)
        .await
        .unwrap();
    let bd_st = analyze_token_breakdown(&snaps_st.lock().unwrap()[0], &[], reg.names().len());
    assert!(
        bd_st.system_tokens < 2_500,
        "system_tokens pada giliran Sampai mana wajib tetap ramping (< 2.500), dapat {}",
        bd_st.system_tokens
    );
}

// =========================================================================
// 5, 6, 7. Review overhead nous/oc + HTML Cache-Control no-store + Lean initial prompt < 2K
// =========================================================================

#[test]
fn v0559_review_overhead_html_cache_control_and_lean_initial_prompt() {
    assert_eq!(provider_base_overhead_tokens("ag/gemini-2.5-flash"), 2_150);
    assert_eq!(
        provider_base_overhead_tokens("nous/upstage/solar-mini4:free"),
        1_800
    );
    assert_eq!(provider_base_overhead_tokens("oc/hy4-flash-free"), 1_800);
    assert_eq!(provider_base_overhead_tokens("openai/gpt-4o-mini"), 0);

    // HTML response wajib memuat no-store agar SPA shell tidak basi di browser/PWA
    let resp = HttpResponse::ok_html("<html><body>ok</body></html>");
    let cc = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Cache-Control"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    assert!(
        cc.contains("no-store") && cc.contains("no-cache") && cc.contains("must-revalidate"),
        "HttpResponse::ok_html wajib menyertakan Cache-Control no-cache, no-store, must-revalidate; dapat: {cc}"
    );

    // Prompt awal sesi baru (non-continuation) tetap < 2.000 token (0 pemborosan token!)
    let dir = temp_dir("lean-budget");
    let reg = default_registry();
    let active = select_initial_toolsets("buat file hello.txt berisi Halo", &dir, false, TurnMode::Execute);
    let specs = active_tool_specs_for_turn(&reg, &active, &HashSet::new(), TurnMode::Execute, false);
    let sys = build_system_prompt(&dir, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo"),
    ];
    let bd = analyze_token_breakdown(&msgs, &specs, reg.names().len());
    assert!(
        bd.total_tokens() < 2_000,
        "prompt awal wajib tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );
}
