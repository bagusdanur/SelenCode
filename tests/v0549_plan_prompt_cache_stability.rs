//! Tes integrasi regresi v0.5.49 — Stabilitas Prompt Cache Prefiks (`update_plan` & `tools`):
//! 1. Pemanggilan `update_plan` berulang di tengah giliran (`pending` -> `in_progress` -> `done`)
//!    TIDAK boleh mengubah 1 byte pun `Role::System` (`snapshot[0]`) agar 30K+ token prompt cache
//!    tidak hangus setiap kali status tahap berubah.
//! 2. Pada giliran panjang (>8 tool call) di mana `plan` tidak aktif sejak awal giliran, harness
//!    TIDAK boleh diam-diam memutasi array `tools` di tengah giliran (mencegah cache miss 25K+ token).
//! 3. Penjaga prompt awal ramping `< 2.000` token tetap terjaga.

use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_counted;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0549_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn system_text(msgs: &[Message]) -> String {
    msgs.iter()
        .filter(|m| m.role == Role::System)
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n---\n")
}

#[tokio::test]
async fn update_plan_updates_never_mutate_system_prompt_prefix_mid_turn() {
    let dir = temp_dir("plan_prefix");
    let captured_sys = Arc::new(Mutex::new(Vec::<String>::new()));

    struct PlanUpdateProv {
        step: AtomicUsize,
        seen_sys: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Provider for PlanUpdateProv {
        fn model_name(&self) -> &str {
            "mock-cache-v0549"
        }

        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            self.seen_sys.lock().unwrap().push(system_text(msgs));
            let cur = self.step.fetch_add(1, Ordering::SeqCst);
            let call = match cur {
                0 => Some(ToolCall {
                    id: "up1".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Buat modul tema", "status": "in_progress"},
                            {"text": "Rakit slide", "status": "pending"}
                        ]
                    }),
                }),
                1 => Some(ToolCall {
                    id: "up2".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Buat modul tema", "status": "done"},
                            {"text": "Rakit slide", "status": "in_progress"}
                        ]
                    }),
                }),
                2 => Some(ToolCall {
                    id: "up3".into(),
                    name: "update_plan".into(),
                    args: json!({
                        "steps": [
                            {"text": "Buat modul tema", "status": "done"},
                            {"text": "Rakit slide", "status": "done"}
                        ]
                    }),
                }),
                _ => None,
            };
            if let Some(tc) = call {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![tc],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 1000,
                        output_tokens: 40,
                        ..Default::default()
                    }),
                })
            } else {
                Ok(AssistantReply {
                    text: "Semua tahap tuntas.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 1200,
                        output_tokens: 30,
                        ..Default::default()
                    }),
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(PlanUpdateProv {
        step: AtomicUsize::new(0),
        seen_sys: captured_sys.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true);
    let mut msgs = Vec::new();
    let big_prompt = "Bangun modul laporan lengkap:\n\
                      1. Buat modul tema dan layout\n\
                      2. Rakit seluruh konten utama\n\
                      3. Verifikasi hasil akhir";
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, big_prompt, 8)
        .await
        .unwrap();
    assert!(ans.contains("tuntas"));

    let history = captured_sys.lock().unwrap();
    assert_eq!(history.len(), 4, "harus ada 4 panggilan LLM (3 update_plan + final)");
    for (idx, sys) in history.iter().enumerate().skip(1) {
        assert_eq!(
            sys, &history[0],
            "Role::System pada panggilan #{} berubah pasca update_plan (akan menghanguskan prompt cache!)",
            idx + 1
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn long_turn_does_not_silently_mutate_tools_array_mid_turn() {
    let dir = temp_dir("tools_stable");
    let captured_tool_counts = Arc::new(Mutex::new(Vec::<usize>::new()));

    struct ManyWritesProv {
        step: AtomicUsize,
        seen_counts: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait]
    impl Provider for ManyWritesProv {
        fn model_name(&self) -> &str {
            "mock-tools-v0549"
        }

        async fn stream_chat(
            &self,
            _msgs: &[Message],
            tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            self.seen_counts.lock().unwrap().push(tools.len());
            let cur = self.step.fetch_add(1, Ordering::SeqCst);
            if cur < 3 {
                // 3 batch x 3 write_file = 9 tool calls (> ambang lama 8)
                let calls = (0..3)
                    .map(|j| ToolCall {
                        id: format!("wf_{cur}_{j}"),
                        name: "write_file".into(),
                        args: json!({
                            "path": format!("f_{cur}_{j}.txt"),
                            "content": "ok\n"
                        }),
                    })
                    .collect();
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: calls,
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                })
            } else {
                Ok(AssistantReply {
                    text: "9 berkas selesai dibuat.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(ManyWritesProv {
        step: AtomicUsize::new(0),
        seen_counts: captured_tool_counts.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true);
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "buat 9 file teks kecil", 8)
        .await
        .unwrap();
    assert!(ans.contains("selesai"));

    let counts = captured_tool_counts.lock().unwrap();
    assert_eq!(counts.len(), 4);
    assert!(
        counts.iter().all(|&c| c == counts[0]),
        "jumlah tools tidak boleh bermutasi diam-diam di tengah giliran (cache bust!): {counts:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0549() {
    let dir = temp_dir("lean_v0549");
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
    assert!(
        bd.total_tokens() < 2_000,
        "Prompt awal ramping wajib tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
