//! Uji regresi & penerimaan v0.5.64 — Hasil Audit Forensik `selen-termux_(4).db`:
//! 1. Hard circuit-breaker `LoopGuard`: `run_shell` dengan `exit code != 0` dihitung sebagai
//!    kegagalan ronde + pengulangan identik `>= 6x` (baik `awk exit code: 2` maupun `update_plan`
//!    non-error identik 10x) memicu `is_stagnated() == true`, sambil tetap menjaga poller/MCP/gate.
//! 2. Fix false positive `SessionEnvFacts`: `command -v node && node -v; command -v jq` (exit 127)
//!    TIDAK lagi menyimpan fakta palsu `missing_cmd:command`, sementara `sh: 1: python3: not found` tetap terekam.
//! 3. Deduplikasi pesan `Role::User` berturut-turut yang belum terjawab (re-send pasca cancel/interupsi,
//!    kasus `#2292`/`#2293` KasKu) mencegah duplikasi prompt + blok Smart Index di SQLite & konteks.
//! 4. Hard read-block di langkah terakhir Selena Improvement: setelah `REVIEW_FINAL_STEP_BUDGET_HINT`
//!    disuntikkan, tool baca (`read_session_transcript`/`skills_list`/`skill_view`/`memory view`) ditolak keras.
//! 5. Fallback `edit_file` bila model mengirim `edits: [{"reason":"a"}]` dummy bersamaan dengan `old`+`new`
//!    top-level yang valid (kasus `#2320` KasKu), serta pagar `< 2.000` token awal tetap terjaga.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::corrector::{
    shell_output_has_nonzero_exit, LoopGuard, LoopWarning, MAX_CONSECUTIVE_IDENTICAL_STAGNATION,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::{
    is_review_read_only_tool_call, run_background_review, DEFAULT_REVIEW_EVENT_MAX_TOKENS,
    REVIEW_FINAL_STEP_BUDGET_HINT,
};
use selencode::agent::{is_duplicate_unanswered_user_msg, run_turn_counted};
use selencode::config::{Config, ProviderCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::env_facts::EnvFactTracker;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

fn env_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0564_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn prod_config(model: &str) -> Config {
    let mut cfg = Config::empty();
    cfg.default_provider = "router".into();
    cfg.providers.insert(
        "router".into(),
        ProviderCfg {
            kind: "openai".into(),
            base_url: Some("https://example.invalid/v1".into()),
            model: model.into(),
            models: Vec::new(),
            api_key_env: "DUMMY".into(),
            api_key: None,
            price_in: None,
            price_out: None,
            context_limit: None,
            fallback: Vec::new(),
        },
    );
    cfg
}

#[test]
fn v0564_loop_guard_breaks_shell_nonzero_exit_and_identical_update_plan_loops() {
    assert_eq!(MAX_CONSECUTIVE_IDENTICAL_STAGNATION, 6);
    assert!(shell_output_has_nonzero_exit(
        "run_shell",
        Some("exit code: 2\nawk: fatal: cannot open file")
    ));
    assert!(!shell_output_has_nonzero_exit(
        "run_shell",
        Some("exit code: 0\nok")
    ));
    assert!(!shell_output_has_nonzero_exit(
        "read_file",
        Some("exit code: 2")
    ));

    // 1. Replay kasus 4,63M token KasKu (`#2184-#2213`): `run_shell` dengan `exit code: 2`
    //    (meski `is_error = false`!) wajib memicu circuit-breaker `is_stagnated()` tepat di ronde #6!
    let mut lg_shell = LoopGuard::with_default_guards();
    let bad_args = json!({"command": "awk 'NR>=1300' /data/data/com.teruks/app.css"});
    let bad_out = "exit code: 2\nawk: fatal: cannot open file `/data/data/com.teruks/app.css'";
    for round in 1..=6 {
        lg_shell.begin_round();
        let w = lg_shell.record_with_result("run_shell", &bad_args, bad_out, false);
        lg_shell.finish_round();
        if round < 6 {
            assert!(
                !lg_shell.is_stagnated(),
                "ronde #{round} belum boleh stagnasi"
            );
        } else {
            assert!(
                lg_shell.is_stagnated(),
                "ronde #6 `run_shell exit code: 2` identik WAJIB memicu circuit-breaker!"
            );
            assert!(matches!(
                w,
                LoopWarning::ConsecutiveIdenticalResult { count: 6, .. }
            ));
        }
    }

    // 2. Replay kasus 10x `update_plan` identik KasKu (`#2031-#2050`, `is_error = false`):
    //    wajib memicu hard circuit-breaker pada pengulangan #6!
    let mut lg_plan = LoopGuard::with_default_guards();
    let plan_args = json!({"steps": [{"text": "Identifikasi state kerja", "status": "done"}]});
    let plan_out = "Rencana diperbarui (1/1 tahap selesai).";
    for round in 1..=6 {
        lg_plan.begin_round();
        let _ = lg_plan.record_with_result("update_plan", &plan_args, plan_out, false);
        lg_plan.finish_round();
        if round < 6 {
            assert!(!lg_plan.is_stagnated());
        } else {
            assert!(
                lg_plan.is_stagnated(),
                "6x `update_plan` identik beruntun WAJIB memicu circuit-breaker!"
            );
        }
    }

    // 3. Penolakan gerbang harness & poller sah tetap TIDAK pernah stagnasi!
    let mut lg_poll = LoopGuard::with_default_guards();
    for _ in 0..8 {
        lg_poll.begin_round();
        let _ = lg_poll.record_with_result(
            "watch_job",
            &json!({"action": "status", "id": "j1"}),
            "running",
            false,
        );
        lg_poll.finish_round();
    }
    assert!(!lg_poll.is_stagnated());
}

#[test]
fn v0564_env_facts_never_marks_shell_builtin_command_as_missing() {
    let dir = temp_dir("env_facts");
    let mut ef = EnvFactTracker::default();

    // Kasus nyata d62b3a8d #2471-#2472: `command -v node && node -v; command -v curl; command -v jq`
    // mengembalikan exit code 127 karena `jq` tidak ada (tanpa teks `not found`).
    let (up, _) = ef.observe_tool_result(
        "run_shell",
        &json!({"command": "command -v node && node -v; command -v curl; command -v jq"}),
        "exit code: 127\n/data/data/com.termux/files/usr/bin/node\nv24.22.3\n/data/data/com.termux/files/usr/bin/curl\n",
        &dir,
    );
    assert!(
        up.is_empty(),
        "command -v berantai tanpa teks not found dilarang membuat fakta palsu missing_cmd:command: {up:?}"
    );
    assert!(!ef.is_known_missing_command("command"));

    // Perintah tunggal builtin `command -v jq` juga tidak boleh menandai `command` hilang!
    let (up2, _) = ef.observe_tool_result(
        "run_shell",
        &json!({"command": "command -v jq"}),
        "exit code: 127\n",
        &dir,
    );
    assert!(up2.is_empty(), "builtin `command` bukan biner hilang: {up2:?}");

    // Sementara error eksplisit `sh: 1: python3: not found` di dalam rantai WAJIB tetap terekam!
    let (up3, _) = ef.observe_tool_result(
        "run_shell",
        &json!({"command": "cd ~/.helbi && python3 script.py"}),
        "exit code: 127\nsh: 1: python3: not found\n",
        &dir,
    );
    assert_eq!(up3.len(), 1);
    assert!(ef.is_known_missing_command("python3"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v0564_dedup_consecutive_unanswered_user_message_on_resend() {
    let raw = "Ada bug ketika buka modal catat transaksi tombol pengeluaran dan pemasukan";
    let m1 = Message::text(
        Role::User,
        format!("{raw}\n\n[Konteks relevan otomatis (Smart Index)]\n### 1. src/lib/Sheet.svelte"),
    );
    let m2 = Message::text(
        Role::User,
        format!("{raw}\n\n[Konteks relevan otomatis (Smart Index)]\n### 1. src/lib/Sheet.svelte"),
    );
    let m_other = Message::text(Role::User, "Jalankan server sekarang");
    let m_asst = Message::text(Role::Assistant, "Siap");

    assert!(is_duplicate_unanswered_user_msg(&m1, &m2, raw));
    assert!(!is_duplicate_unanswered_user_msg(&m1, &m_other, "Jalankan server sekarang"));
    assert!(!is_duplicate_unanswered_user_msg(&m_asst, &m2, raw));

    // Uji integrasi run_turn_counted: bila pesan terakhir di `messages` sudah berisi user prompt
    // yang sama (belum dijawab assistant karena giliran sebelumnya di-cancel), tidak boleh ganda!
    struct SimpleOkProvider;
    #[async_trait]
    impl Provider for SimpleOkProvider {
        fn model_name(&self) -> &str {
            "mock-v0564"
        }
        async fn stream_chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            Ok(AssistantReply {
                text: "Sudah saya cek.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 400,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            })
        }
    }

    let dir = temp_dir("dedup_user");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "mock-v0564", "Dedup test")
        .unwrap();
    let reg = default_registry();
    let mut ctx = Ctx::new(dir.clone(), true);
    ctx.store = Some(store.clone());
    ctx.session_id = Some(sid.clone());

    let mut msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, raw),
    ];
    store.save_message(&sid, &msgs[1]).unwrap();

    let _ = run_turn_counted(Arc::new(SimpleOkProvider), &reg, &mut ctx, &mut msgs, raw, 4)
        .await
        .unwrap();

    let user_count_mem = msgs.iter().filter(|m| m.role == Role::User).count();
    assert_eq!(
        user_count_mem, 1,
        "pesan Role::User identik yang belum terjawab tidak boleh terduplikasi di memori!"
    );
    let saved = store.load_messages(&sid).unwrap();
    let user_count_db = saved.iter().filter(|m| m.role == Role::User).count();
    assert_eq!(
        user_count_db, 1,
        "pesan Role::User identik yang belum terjawab tidak boleh terduplikasi di SQLite!"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v0564_review_final_step_blocks_read_only_tools_after_hint() {
    assert!(is_review_read_only_tool_call("read_session_transcript", &json!({})));
    assert!(is_review_read_only_tool_call("skills_list", &json!({})));
    assert!(is_review_read_only_tool_call("skill_view", &json!({"name": "x"})));
    assert!(is_review_read_only_tool_call("memory", &json!({"action": "view"})));
    assert!(!is_review_read_only_tool_call("memory", &json!({"action": "add", "content": "x"})));
    assert!(!is_review_read_only_tool_call("skill_manage", &json!({"action": "patch", "name": "x"})));

    let _guard = env_lock().lock().await;
    let data_root = temp_dir("rev_block_data");
    let proj_dir = temp_dir("rev_block_proj");
    let cwd_str = proj_dir.to_string_lossy().to_string();
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe {
        std::env::set_var("SELENCODE_DATA_DIR", &data_root);
    }

    let store = Store::open_at(&data_root.join("selen.db")).unwrap();
    let sid = store
        .create_session(&cwd_str, "router", "Helbi/deepseek-v4.1-flash-1017", "Review read block")
        .unwrap();
    let msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, "Tolong rapikan skrip rilis."),
        Message::text(Role::Assistant, "Oke saya langsung push."),
        Message::text(
            Role::User,
            "Koreksi! Bukan begitu — wajib jalankan cargo test dulu sebelum rilis.",
        ),
        Message::text(Role::Assistant, "Baik, saya perbaiki."),
    ];

    let mut cfg = prod_config("Helbi/deepseek-v4.1-flash-1017");
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    // Override eksplisit pagu ketat 27.000 untuk memverifikasi blokir tool baca pada langkah terakhir.
    cfg.review.max_tokens = 27_000;

    struct StubbornReadReviewProvider {
        replies: Mutex<Vec<AssistantReply>>,
        recorded: Mutex<Vec<Vec<Message>>>,
    }
    #[async_trait]
    impl Provider for StubbornReadReviewProvider {
        fn model_name(&self) -> &str {
            "Helbi/deepseek-v4.1-flash-1017"
        }
        async fn stream_chat(
            &self,
            messages: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            self.recorded.lock().unwrap().push(messages.to_vec());
            Ok(self.replies.lock().unwrap().pop().unwrap_or(AssistantReply {
                text: "TIDAK_BERUBAH".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 4_500,
                    output_tokens: 60,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            }))
        }
    }

    let mut replies = vec![
        // Call #1: baca skills_list (sisa masih cukup -> belum ada hint)
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "r1".into(),
                name: "skills_list".into(),
                args: json!({}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 7_500,
                output_tokens: 150,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        },
        // Call #2: baca transkrip -> memicu REVIEW_FINAL_STEP_BUDGET_HINT untuk Call #3
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "r2".into(),
                name: "read_session_transcript".into(),
                args: json!({"offset": 0, "limit": 10}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 8_200,
                output_tokens: 150,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        },
        // Call #3: model bandel tetap coba baca `skills_list`! Harus DITOLAK keras pada dispatch,
        // lalu tetap masih muat 1x lagi untuk Call #4 bila pemakaian kecil -> di sini kita beri input_tokens 5_000
        // agar Call #4 dapat melihat hasil DITOLAK dan langsung menulis `memory`!
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "r3".into(),
                name: "skills_list".into(),
                args: json!({}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 4_500,
                output_tokens: 80,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        },
        // Call #4: sesudah tool baca ditolak keras, model menulis `memory`!
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "r4".into(),
                name: "memory".into(),
                args: json!({
                    "action": "add",
                    "target": "memory",
                    "content": "Wajib jalankan cargo test sebelum rilis."
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(Usage {
                input_tokens: 4_800,
                output_tokens: 100,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
        },
    ];
    replies.reverse();
    let prov = Arc::new(StubbornReadReviewProvider {
        replies: Mutex::new(replies),
        recorded: Mutex::new(Vec::new()),
    });

    let outcome = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("setelah tool baca ditolak keras, penulisan memory di Call #4 wajib berhasil!");
    assert_eq!(outcome.applied.len(), 1);

    let calls = prov.recorded.lock().unwrap().clone();
    assert_eq!(calls.len(), 4);
    let call3_tool_res: String = calls[2]
        .last()
        .unwrap()
        .content
        .iter()
        .filter_map(|b| match b {
            Block::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(call3_tool_res.contains(REVIEW_FINAL_STEP_BUDGET_HINT));

    let call4_tool_res: String = calls[3]
        .last()
        .unwrap()
        .content
        .iter()
        .filter_map(|b| match b {
            Block::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        call4_tool_res.contains("DITOLAK (langkah terakhir review)"),
        "tool baca bandel pada Call #3 wajib ditolak keras: {call4_tool_res}"
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0564_edit_file_falls_back_to_top_level_old_new_and_lean_prompt_under_2000() {
    let dir = temp_dir("edit_fallback");
    let target = dir.join("sample.css");
    std::fs::write(&target, ".btn {\n  gap: 4px;\n}\n").unwrap();

    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true);
    let edit_tool = reg.get("edit_file").expect("edit_file tersedia");

    // Replay kasus nyata KasKu #2320: model mengirim dummy `edits: [{"reason":"a"}]`
    // bersamaan dengan `old` + `new` top-level yang valid!
    let res = edit_tool
        .run(
            json!({
                "path": "sample.css",
                "edits": [{"reason": "a"}],
                "old": "gap: 4px;",
                "new": "gap: 8px;"
            }),
            &ctx,
        )
        .await
        .expect("edit_file wajib fallback ke top-level old/new saat edits dummy");
    assert!(res.contains("sample.css"), "{res}");
    let updated = std::fs::read_to_string(&target).unwrap();
    assert!(updated.contains("gap: 8px;"), "{updated}");

    // Pagar prompt awal < 2.000 token tetap utuh (0 overhead)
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
        "prompt awal wajib tetap < 2.000 token: {}",
        bd.total_tokens()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
