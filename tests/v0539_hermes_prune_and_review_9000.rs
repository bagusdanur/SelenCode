//! Tes regresi menyeluruh v0.5.39:
//! 1. Port eksak Hermes `reanchor_current_turn_user_idx` + `_keep_running_turn` (fail-closed)
//!    untuk memperbaiki bug amnesia pasca-`compact_messages_structured` (T35).
//! 2. Port eksak Hermes `demote_stale_tail_tools` (`LEAN_TAIL_KEEP_TOOL_ROUNDS = 6`,
//!    `LEAN_TAIL_DEMOTE_MIN_CHARS = 1_500`) untuk membatasi pembengkakan giliran maraton (T34)
//!    sambil melindungi utuh 6 ronde tool terbaru.
//! 3. Addendum v0.5.36 — Pagu Review/Fork naik `5.000 -> 9.000` token/panggilan dengan pagu
//!    total per event bawaan `27.000` token (`review.max_tokens`), menjaga pagar agent utama tetap.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt,
    proactive_prune_context_with_archive_protecting_turn,
    prune_old_tool_results_with_archive_protecting_turn, reanchor_current_turn_user_idx,
    LEAN_TAIL_DEMOTE_MIN_CHARS, LEAN_TAIL_KEEP_TOOL_ROUNDS,
};
use selencode::agent::plan::TurnMode;
use selencode::agent::review::{
    estimate_review_request_tokens, provider_base_overhead_tokens, run_background_review,
    DEFAULT_REVIEW_EVENT_MAX_TOKENS, MAX_REVIEW_CALL_INPUT_TOKENS,
};
use selencode::config::{Config, ProviderCfg, ReviewCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

fn env_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0539_{tag}_{}",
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

struct ForkProvider {
    model: String,
    replies: Mutex<Vec<AssistantReply>>,
    seen_est_tokens: Mutex<Vec<u64>>,
    call_count: AtomicUsize,
}

impl ForkProvider {
    fn new(model: &str, mut replies: Vec<AssistantReply>) -> Self {
        replies.reverse();
        Self {
            model: model.to_string(),
            replies: Mutex::new(replies),
            seen_est_tokens: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Provider for ForkProvider {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn stream_chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        let ag_overhead = provider_base_overhead_tokens(&self.model);
        let est = estimate_review_request_tokens(messages, tools).saturating_add(ag_overhead);
        self.seen_est_tokens.lock().unwrap().push(est);
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let mut r = self
            .replies
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| AssistantReply {
                text: "TIDAK_BERUBAH: selesai".to_string(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: None,
            });
        if r.usage.is_none() {
            r.usage = Some(Usage {
                input_tokens: est,
                output_tokens: 120,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            });
        }
        Ok(r)
    }
}

#[test]
fn hermes_reanchor_and_fail_closed_after_compaction() {
    let archive_dir = temp_dir("reanchor");
    let big_read = format!(
        "// Svelte component\n{}",
        "export const line = 1;\n".repeat(90)
    );

    // Simulasi sesi sesudah `compact_messages_structured` menyusutkan 1.900 pesan menjadi 7 pesan:
    // indeks lama (mis. 1852) kini basi; `reanchor_current_turn_user_idx` harus menemukan idx 2.
    let mut msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::Assistant, "[Ringkasan sesi lama]"),
        Message::text(Role::User, "Perbaiki bug responsif mobile sekarang"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "rf_1".into(),
                name: "read_file".into(),
                args: json!({"path": "App.svelte"}),
            }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: "rf_1".into(),
                content: big_read.clone(),
                is_error: false,
            }],
        },
        Message::text(Role::Assistant, "Menganalisis tata letak..."),
        Message::text(Role::Assistant, "Siap melakukan edit..."),
    ];

    // 1. Indeks basi pasca-compaction (1852) WAJIB fail-closed (0 dipangkas, isi utuh)!
    let stale_pruned = prune_old_tool_results_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        2,
        Some(1852),
    );
    assert_eq!(
        stale_pruned, 0,
        "indeks basi pasca-compaction wajib fail-closed"
    );

    // 2. Indeks non-User (0 = System) juga WAJIB fail-closed!
    let non_user_pruned =
        prune_old_tool_results_with_archive_protecting_turn(&mut msgs, &archive_dir, 2, Some(0));
    assert_eq!(non_user_pruned, 0, "indeks non-User wajib fail-closed");

    let non_user_proactive = proactive_prune_context_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        50_000,
        1_000,
        1,
        2,
        false,
        Some(1852),
    );
    assert_eq!(
        non_user_proactive.pruned_count, 0,
        "proactive prune indeks basi wajib fail-closed"
    );

    // 3. `reanchor_current_turn_user_idx` menemukan baris User di idx 2 dan melindungi `rf_1` utuh!
    let turn_start = reanchor_current_turn_user_idx(&msgs).expect("baris User wajib ditemukan");
    assert_eq!(turn_start, 2);
    let pruned_reanchored = prune_old_tool_results_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        2,
        Some(turn_start),
    );
    assert_eq!(pruned_reanchored, 0);
    if let Block::ToolResult { content, .. } = &msgs[4].content[0] {
        assert_eq!(
            content, &big_read,
            "read_file pasca-compaction wajib utuh sesudah re-anchor"
        );
    } else {
        panic!("expected tool result");
    }

    // 4. Bila tidak ada baris Role::User sama sekali, `reanchor_current_turn_user_idx` mengembalikan None.
    let no_user = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::Assistant, "Ringkasan saja"),
    ];
    assert_eq!(reanchor_current_turn_user_idx(&no_user), None);

    let _ = std::fs::remove_dir_all(&archive_dir);
}

#[test]
fn hermes_lean_tail_6_rounds_bounds_marathon_turn() {
    assert_eq!(LEAN_TAIL_KEEP_TOOL_ROUNDS, 6);
    assert_eq!(LEAN_TAIL_DEMOTE_MIN_CHARS, 1_500);

    let archive_dir = temp_dir("marathon");
    let mut msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, "Kerjakan refactoring maraton 12 ronde"),
    ];

    // 12 ronde tool di dalam SATU giliran aktif (mirip T34):
    // - Ronde 1 membawa 2 hasil: satu besar (>= 1.500 char) & satu kecil (800 char < 1.500).
    // - Ronde 2..=12 membawa hasil besar dari variasi tool (read_file, search_text, run_shell).
    let small_ok = "k".repeat(800);
    let big_payload = |round: usize| {
        format!(
            "// ROUND_{round:02}_START\n{}",
            format!("const r{round} = 1;\n").repeat(160)
        )
    };
    let mut tool_msg_indices: Vec<usize> = Vec::new();

    for round in 1..=12 {
        let tname = match round % 3 {
            1 => "read_file",
            2 => "search_text",
            _ => "run_shell",
        };
        let mut uses = vec![Block::ToolUse {
            id: format!("c_{round}"),
            name: tname.into(),
            args: json!({"path": format!("file_{round}.ts")}),
        }];
        let mut results = vec![Block::ToolResult {
            id: format!("c_{round}"),
            content: big_payload(round),
            is_error: false,
        }];
        if round == 1 {
            uses.push(Block::ToolUse {
                id: "c_1_small".into(),
                name: "edit_file".into(),
                args: json!({"path": "file_1.ts"}),
            });
            results.push(Block::ToolResult {
                id: "c_1_small".into(),
                content: small_ok.clone(),
                is_error: false,
            });
        }
        msgs.push(Message {
            role: Role::Assistant,
            content: uses,
        });
        tool_msg_indices.push(msgs.len());
        msgs.push(Message {
            role: Role::Tool,
            content: results,
        });
    }

    let turn_start = reanchor_current_turn_user_idx(&msgs).unwrap();
    assert_eq!(turn_start, 1);

    let pruned = prune_old_tool_results_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        2,
        Some(turn_start),
    );
    // Ronde 1..=6 (6 hasil besar) WAJIB di-demote; hasil kecil di ronde 1 (< 1.500 char)
    // & ronde 7..=12 (6 ronde terbaru) WAJIB utuh!
    assert_eq!(
        pruned, 6,
        "tepat 6 hasil tool besar (> 6 ronde terbaru) harus di-demote"
    );

    for round in 1..=6 {
        let idx = tool_msg_indices[round - 1];
        if let Block::ToolResult { content, .. } = &msgs[idx].content[0] {
            assert!(
                content.contains("diringkas — arsip:"),
                "ronde lama {round} (>= 1.500 char) harus di-demote: {content}"
            );
        } else {
            panic!("expected tool result");
        }
    }
    if let Block::ToolResult { content, .. } = &msgs[tool_msg_indices[0]].content[1] {
        assert_eq!(
            content, &small_ok,
            "hasil < LEAN_TAIL_DEMOTE_MIN_CHARS (1.500) di giliran aktif harus tetap utuh"
        );
    }

    // Ronde 7..=12 (6 ronde tool terbaru): SEMUA tool (read_file, search_text, run_shell) 100% utuh!
    for round in 7..=12 {
        let idx = tool_msg_indices[round - 1];
        if let Block::ToolResult { content, .. } = &msgs[idx].content[0] {
            assert_eq!(
                content,
                &big_payload(round),
                "ronde baru {round} (dalam 6 ronde terbaru) dilarang diringkas!"
            );
        } else {
            panic!("expected tool result");
        }
    }

    // Proactive prune pada kondisi maraton juga wajib mempertahankan ronde 7..=12 utuh!
    let _ = proactive_prune_context_with_archive_protecting_turn(
        &mut msgs,
        &archive_dir,
        60_000,
        1_000,
        1,
        2,
        false,
        Some(turn_start),
    );
    for round in 7..=12 {
        let idx = tool_msg_indices[round - 1];
        if let Block::ToolResult { content, .. } = &msgs[idx].content[0] {
            assert_eq!(
                content,
                &big_payload(round),
                "proactive prune dilarang memangkas 6 ronde tool terbaru (ronde {round})!"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&archive_dir);
}

#[tokio::test]
async fn addendum_review_9000_rich_transcript_completes_patch_with_ag_overhead() {
    let _guard = env_lock().lock().await;

    // v0.5.76: pagu review kini berbasis tekanan jendela model aktif (Hermes 75% jendela / fallback 120k,
    // langit-langit patologi 96k/call) agar siklus review wajar tidak mati di angka 9.000/27.000.
    assert_eq!(MAX_REVIEW_CALL_INPUT_TOKENS, 96_000);
    assert_eq!(DEFAULT_REVIEW_EVENT_MAX_TOKENS, 120_000);
    assert_eq!(ReviewCfg::default().max_tokens, 120_000);

    let data_root = temp_dir("rev9k_data");
    let proj_dir = temp_dir("rev9k_proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe {
        std::env::set_var("SELENCODE_DATA_DIR", &data_root);
    }

    // Skill proyek kaya (~2.400 char) + transkrip kaya sehingga total request termasuk
    // overhead `ag/*` (+2.150) berada di kisaran 5.001..=9.000 token (dulu gagal di pagu 5.000!).
    let skill_dir = proj_dir.join(".selencode").join("skills").join("deploy-box");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let long_notes =
        "Catatan prosedur operasional staging & verifikasi berkala untuk box produksi.\n"
            .repeat(28);
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: deploy-box\ndescription: Prosedur rilis binary ke box produksi\n---\n\n\
             # Deploy Box\n\n\
             1. Bangun artefak release lokal lalu unggah.\n\
             2. Kirim binary ke `/tmp/staging-bin` untuk pengujian.\n\
             3. Verifikasi health check layanan.\n\n\
             ## Catatan Tambahan\n{long_notes}"
        ),
    )
    .unwrap();

    let store = Store::open_at(&data_root.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &proj_dir.to_string_lossy(),
            "router",
            "ag/gemini-4-hydrogen-medium",
            "Rich transcript review 9000",
        )
        .unwrap();

    // Bangun transkrip kaya (> 6.000 char) dengan koreksi eksplisit yang menamai skill `deploy-box`.
    let mut msgs = vec![Message::text(Role::System, "Kamu Selena")];
    for i in 1..=6 {
        msgs.push(Message::text(
            Role::User,
            format!(
                "Langkah {i}: tolong cek konfigurasi layanan, log build, dan struktur direktori rilis di box. {}",
                "detail konteks sesi yang panjang agar transkrip kaya. ".repeat(14)
            ),
        ));
        msgs.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: format!("t_{i}"),
                name: "run_shell".into(),
                args: json!({"command": format!("echo check-{i}")}),
            }],
        });
        msgs.push(Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: format!("t_{i}"),
                content: format!(
                    "exit code: 0\ncheck-{i} ok\n{}",
                    "log baris verifikasi\n".repeat(12)
                ),
                is_error: false,
            }],
        });
        msgs.push(Message::text(
            Role::Assistant,
            format!("Pemeriksaan langkah {i} selesai dan tercatat rapi."),
        ));
    }
    msgs.push(Message::text(
        Role::User,
        "Bukan begitu! Di skill deploy-box aturannya salah: JANGAN kirim binary ke `/tmp/staging-bin` karena hilang saat reboot, harusnya selalu ke `/data/workspace/releases`.",
    ));
    msgs.push(Message::text(
        Role::Assistant,
        "Baik, saya catat koreksinya untuk skill deploy-box: gunakan `/data/workspace/releases`.",
    ));

    let mut cfg = prod_config("ag/gemini-4-hydrogen-medium");
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;

    let prov = Arc::new(ForkProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "rv_1".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "deploy-box"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "rv_2".into(),
                    name: "skill_manage".into(),
                    args: json!({
                        "action": "patch",
                        "name": "deploy-box",
                        "old_text": "2. Kirim binary ke `/tmp/staging-bin` untuk pengujian.",
                        "new_text": "2. Kirim binary ke `/data/workspace/releases` karena `/tmp` terhapus saat reboot.",
                        "reason": "ganti path rilis di tempatnya sesuai koreksi pemilik"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
            },
            AssistantReply {
                text: "Skill deploy-box sudah diperbarui di tempatnya.".into(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
                usage: None,
            },
        ],
    ));

    let outcome = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("fork review pada transkrip kaya wajib menyelesaikan patch di bawah pagu 9.000");

    assert_eq!(
        outcome.report_message.as_deref(),
        Some("💾 Selena improvement: Skill 'deploy-box' patched")
    );
    let updated_skill = std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
    assert!(
        updated_skill.contains("/data/workspace/releases"),
        "{updated_skill}"
    );
    assert!(
        !updated_skill.contains("/tmp/staging-bin"),
        "{updated_skill}"
    );

    let seen = prov.seen_est_tokens.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().any(|&e| e > 5_000),
        "transkrip kaya + overhead ag/* harus memanfaatkan ruang baru > 5.000 token: {seen:?}"
    );
    for &e in &seen {
        assert!(
            e <= MAX_REVIEW_CALL_INPUT_TOKENS,
            "setiap panggilan fork wajib <= {MAX_REVIEW_CALL_INPUT_TOKENS}, dapat {e}"
        );
    }

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn addendum_review_9000_enforces_hard_per_event_cap() {
    let _guard = env_lock().lock().await;

    let data_root = temp_dir("rev9k_cap_data");
    let proj_dir = temp_dir("rev9k_cap_proj");
    let cwd_str = proj_dir.to_string_lossy().to_string();
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe {
        std::env::set_var("SELENCODE_DATA_DIR", &data_root);
    }

    let store = Store::open_at(&data_root.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &cwd_str,
            "router",
            "ag/gemini-4-hydrogen-medium",
            "Cap test",
        )
        .unwrap();

    let msgs = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, "Tolong siapkan rilis baru sekarang."),
        Message::text(Role::Assistant, "Saya langsung push ke main ya."),
        Message::text(
            Role::User,
            "Koreksi! Bukan begitu — mulai sekarang selalu pakai `cargo check` sebelum rilis agar tidak gagal build.",
        ),
        Message::text(Role::Assistant, "Siap, dicatat."),
    ];

    // Pagu total per event sempit (9.000 token): panggilan 1 memakai 6.700 token, sehingga langkah
    // fork ke-2 yang akan membawa total event > 9.000 WAJIB dihentikan sebelum dipanggil!
    let mut cfg = prod_config("ag/gemini-4-hydrogen-medium");
    cfg.review.enabled = true;
    cfg.review.cooldown_mins = 0;
    cfg.review.max_tokens = 9_000;

    let prov = Arc::new(ForkProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "loop_1".into(),
                    name: "skills_list".into(),
                    args: json!({}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 6_500,
                    output_tokens: 200,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "loop_2".into(),
                    name: "skills_list".into(),
                    args: json!({}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
            },
        ],
    ));

    let out = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap();
    assert!(
        out.is_none(),
        "fork tanpa perubahan yang terhenti pagu event harus diam"
    );
    assert_eq!(
        prov.call_count.load(Ordering::SeqCst),
        1,
        "langkah fork ke-2 tidak boleh dipanggil karena melewati pagu total per event!"
    );

    let runs = store.list_recent_review_runs(&cwd_str, 5).unwrap();
    assert!(!runs.is_empty());
    assert!(
        runs[0]
            .no_change_reason
            .contains("pagu token total per event review"),
        "alasan penghentian pagu event wajib tercatat di review_runs: {:?}",
        runs[0].no_change_reason
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged() {
    let dir = temp_dir("main_lean");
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
        "pagar ramping agent utama tidak boleh terpengaruh addendum review 9.000: total={}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
