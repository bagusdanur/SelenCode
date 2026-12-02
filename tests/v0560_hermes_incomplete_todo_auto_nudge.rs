//! Uji regresi & penerimaan v0.5.60 — Hermes Incomplete-Todo Auto-Nudge Terpagar:
//! 1. Saat model berhenti di tengah giliran sesudah melakukan aksi (`tool_calls_executed > 0`) sementara
//!    masih ada tahap `update_plan` berstatus `[>]`/`[ ]`, harness menyisipkan nudge lanjutan otomatis
//!    sehingga sisa tahap dituntaskan dalam 1 giliran tanpa memutasi `snapshot[0]` (prompt cache utuh).
//! 2. Pagar keras: tidak pernah menyala pada permintaan berhenti parsial (`"tahap 1 saja dulu lalu berhenti"`),
//!    pertanyaan klarifikasi/blocker (`?`, `"silakan pilih"`, `"permission denied"`), atau `status_only_turn`.
//! 3. Anti-loop keras: bila nudge pertama tidak menghasilkan aksi tool baru (0 progres), loop langsung
//!    berhenti tanpa mengulang nudge ke-2; maksimal `MAX_INCOMPLETE_TODO_NUDGES = 2` per giliran.
//! 4. Prompt awal sesi baru tetap `< 2.000` token (0 pemborosan token tambahan).

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::{
    build_incomplete_todo_nudge, prompt_requests_partial_stop, reply_awaits_user_or_blocked,
    run_turn_counted, MAX_INCOMPLETE_TODO_NUDGES,
};
use selencode::providers::{
    AssistantReply, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::tools::plan::PlanStep;
use selencode::tools::toolsets::{active_tool_specs_for_turn, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0560_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn v0560_partial_stop_blocker_and_nudge_format_helpers() {
    assert_eq!(MAX_INCOMPLETE_TODO_NUDGES, 2);

    assert!(prompt_requests_partial_stop(
        "Selesaikan TAHAP 1 saja dulu lalu berhenti dan laporkan"
    ));
    assert!(prompt_requests_partial_stop("Kerjakan 1 tahap dulu, jangan lanjut"));
    assert!(prompt_requests_partial_stop("Complete stage 1 and stop after"));
    assert!(!prompt_requests_partial_stop("Lanjutkan"));
    assert!(!prompt_requests_partial_stop("Kerjakan semua tahap sampai selesai"));

    assert!(reply_awaits_user_or_blocked(""));
    assert!(reply_awaits_user_or_blocked("Mau lanjut pakai ESM atau CommonJS?"));
    assert!(reply_awaits_user_or_blocked("Silakan pilih opsi 1 atau 2."));
    assert!(reply_awaits_user_or_blocked("Gagal karena permission denied."));
    assert!(reply_awaits_user_or_blocked("Diminta berhenti di sini."));
    assert!(!reply_awaits_user_or_blocked(
        "calc.js berhasil diperbarui. Status TAHAP 2 belum selesai."
    ));

    let all_done = vec![PlanStep {
        text: "Tahap 1".into(),
        status: "done".into(),
    }];
    assert!(build_incomplete_todo_nudge(&all_done).is_none());

    let pending = vec![
        PlanStep {
            text: "Tahap 1".into(),
            status: "done".into(),
        },
        PlanStep {
            text: "Tahap 2".into(),
            status: "in_progress".into(),
        },
        PlanStep {
            text: "Tahap 3".into(),
            status: "pending".into(),
        },
    ];
    let nudge = build_incomplete_todo_nudge(&pending).expect("wajib ada nudge");
    assert!(nudge.contains("[LANJUTKAN TODO BELUM SELESAI]"));
    assert!(nudge.contains("2/3"));
    assert!(nudge.contains("[>] Tahap 2"));
    assert!(nudge.contains("[ ] Tahap 3"));
}

#[tokio::test]
async fn v0560_auto_nudge_finishes_remaining_todo_in_same_turn_and_preserves_sys_prefix() {
    let dir = temp_dir("auto-nudge-ok");
    std::fs::write(dir.join("calc.js"), "exports.add = (a,b) => a + b;\n").unwrap();

    struct MidStopThenFinishProv {
        calls: AtomicUsize,
        sys_prefixes: Arc<Mutex<Vec<String>>>,
        saw_nudge_msg: Arc<Mutex<bool>>,
    }
    #[async_trait]
    impl Provider for MidStopThenFinishProv {
        fn model_name(&self) -> &str {
            "mock-v0560-nudge"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            if let Some(first_sys) = msgs.first().filter(|m| m.role == Role::System) {
                self.sys_prefixes.lock().unwrap().push(first_sys.plain_text());
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "u1".into(),
                        name: "update_plan".into(),
                        args: json!({
                            "steps": [
                                {"text": "Buat add/sub", "status": "done"},
                                {"text": "Tambah mul/div", "status": "in_progress"},
                                {"text": "Buat test.js", "status": "pending"}
                            ]
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 100,
                        output_tokens: 20,
                        ..Default::default()
                    }),
                }),
                1 => {
                    // Model berhenti prematur di tengah jalan (masih ada 2/3 tahap belum done!)
                    Ok(AssistantReply {
                        text: "calc.js sedang diperbarui, tahap 2 belum selesai.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: Some("stop".into()),
                        usage: Some(Usage {
                            input_tokens: 120,
                            output_tokens: 15,
                            ..Default::default()
                        }),
                    })
                }
                2 => {
                    // Harus menerima pesan nudge `[LANJUTKAN TODO BELUM SELESAI]`!
                    let has_nudge = msgs
                        .iter()
                        .any(|m| m.role == Role::User && m.plain_text().contains("[LANJUTKAN TODO BELUM SELESAI]"));
                    *self.saw_nudge_msg.lock().unwrap() = has_nudge;
                    Ok(AssistantReply {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "u2".into(),
                            name: "update_plan".into(),
                            args: json!({
                                "steps": [
                                    {"text": "Buat add/sub", "status": "done"},
                                    {"text": "Tambah mul/div", "status": "done"},
                                    {"text": "Buat test.js", "status": "done"}
                                ]
                            }),
                        }],
                        finish_reason: Some("tool_calls".into()),
                        usage: None,
                    })
                }
                _ => Ok(AssistantReply {
                    text: "Seluruh tahap 1-3 sudah tuntas dan terverifikasi.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let sys_prefixes = Arc::new(Mutex::new(Vec::new()));
    let saw_nudge_msg = Arc::new(Mutex::new(false));
    let prov: Arc<dyn Provider> = Arc::new(MidStopThenFinishProv {
        calls: AtomicUsize::new(0),
        sys_prefixes: sys_prefixes.clone(),
        saw_nudge_msg: saw_nudge_msg.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true).with_resumed_session(true);
    let mut msgs = vec![
        Message::text(Role::System, "sys lama"),
        Message::text(Role::User, "Buat kalkulator bertahap"),
        Message::text(Role::Assistant, "Tahap 1 selesai."),
    ];
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Lanjutkan", 8)
        .await
        .unwrap();

    assert!(*saw_nudge_msg.lock().unwrap(), "nudge todo wajib dikirim saat berhenti prematur");
    assert!(ans.contains("Seluruh tahap 1-3 sudah tuntas"));
    assert!(
        ctx.plan_state.lock().unwrap().iter().all(|s| s.status == "done"),
        "seluruh tahap wajib done sesudah giliran selesai"
    );
    // Prefiks `snapshot[0]` antara sebelum nudge (call 1) dan sesudah nudge (call 2) WAJIB 100% byte-identik!
    let prefixes = sys_prefixes.lock().unwrap();
    assert!(prefixes.len() >= 3);
    assert_eq!(
        prefixes[1], prefixes[2],
        "nudge lanjutan dilarang memutasi snapshot[0] agar prompt cache tetap utuh"
    );
}

#[tokio::test]
async fn v0560_auto_nudge_respects_partial_stop_and_no_progress_cap() {
    let dir = temp_dir("auto-nudge-guards");
    let reg = default_registry();

    // Kasus A: user meminta berhenti setelah tahap 1 ("saja dulu lalu berhenti") -> 0 nudge!
    struct PartialStopProv {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for PartialStopProv {
        fn model_name(&self) -> &str {
            "mock-v0560-partial"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "p1".into(),
                        name: "update_plan".into(),
                        args: json!({
                            "steps": [
                                {"text": "Tahap 1", "status": "done"},
                                {"text": "Tahap 2", "status": "pending"}
                            ]
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                });
            }
            Ok(AssistantReply {
                text: "Tahap 1 selesai sesuai permintaan.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }
    let prov_a = Arc::new(PartialStopProv {
        calls: AtomicUsize::new(0),
    });
    let ctx_a = Ctx::new(dir.clone(), true);
    let mut msgs_a = Vec::new();
    let _ = run_turn_counted(
        prov_a.clone(),
        &reg,
        &ctx_a,
        &mut msgs_a,
        "Selesaikan tahap 1 saja dulu lalu berhenti",
        6,
    )
    .await
    .unwrap();
    assert_eq!(
        prov_a.calls.load(Ordering::SeqCst),
        2,
        "tidak boleh ada nudge ketika user memang menyuruh berhenti di tahap 1"
    );

    // Kasus B: model tidak melakukan tool call baru sesudah nudge #1 -> langsung berhenti (tidak membuang nudge #2!)
    struct StubbornStopProv {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for StubbornStopProv {
        fn model_name(&self) -> &str {
            "mock-v0560-stubborn"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "s1".into(),
                        name: "update_plan".into(),
                        args: json!({
                            "steps": [
                                {"text": "Tahap 1", "status": "done"},
                                {"text": "Tahap 2", "status": "in_progress"}
                            ]
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                });
            }
            Ok(AssistantReply {
                text: "Masih berhenti di tahap 2.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }
    let prov_b = Arc::new(StubbornStopProv {
        calls: AtomicUsize::new(0),
    });
    let ctx_b = Ctx::new(dir.clone(), true).with_resumed_session(true);
    let mut msgs_b = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "Mulai"),
        Message::text(Role::Assistant, "Siap"),
    ];
    let _ = run_turn_counted(prov_b.clone(), &reg, &ctx_b, &mut msgs_b, "Lanjutkan", 8)
        .await
        .unwrap();
    // Call 0 = update_plan, Call 1 = stop -> nudge #1, Call 2 = stop tanpa tool baru -> BERHENTI! (Total tepat 3 call)
    assert_eq!(
        prov_b.calls.load(Ordering::SeqCst),
        3,
        "bila nudge #1 menghasilkan 0 progres tool baru, loop wajib langsung berhenti tanpa nudge #2"
    );

    // Pagar prompt awal < 2.000 token (0 pemborosan token tambahan!)
    let active = select_initial_toolsets(
        "buat file hello.txt berisi Halo",
        &dir,
        false,
        TurnMode::Execute,
    );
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
