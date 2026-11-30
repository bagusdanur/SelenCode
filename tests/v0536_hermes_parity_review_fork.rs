//! Tes integrasi Brief v0.5.36 — Selena Improvement: Perilaku Disamakan dengan Hermes, Nama Tetap Selen.
//!
//! Memverifikasi secara deterministik (mock provider, tanpa uji live/token):
//! 1. Skenario koreksi bernama-skill pada skill milik pengguna (direct commit via fork berperkakas
//!    `skill_view` -> `skill_manage(action="patch")`): patch in-place tanpa "UPDATE:"/"Catatan:",
//!    format laporan persis `💾 Selena improvement: Skill '<nama>' patched` (tanpa merek Hermes),
//!    giliran 1 pemakai `skill_view` tidak membakar cooldown 10 menit sebelum koreksi giliran 2,
//!    dan `/review undo` memulihkan berkas byte-for-byte.
//! 2. Skenario pelajaran baru: fork memanggil `skill_manage(action="create")` -> skill tercipta di
//!    `<user_skills_dir>/improvement/<nama>/SKILL.md` (`origin: selena-improvement`), laporan persis
//!    `💾 Selena improvement: Skill '<nama>' created`, dan `/review undo` menghapus berkas baru tsb.
//! 3. Format referensi dalam kurung + gabungan ` · ` + memory:
//!    `💾 Selena improvement: Skill '<nama>' patched · Skill '<nama>' patched (references/paths.md) · Memory updated`.
//! 4. Review diam tanpa perubahan tetap diam ke pengguna (`Ok(None)`, `report_text == ""`),
//!    tetapi `review_runs.no_change_reason` WAJIB terisi non-kosong (baik dari `TIDAK_BERUBAH: ...`
//!    maupun fallback diagnostik saat model diam polos).
//! 5. Penjaga fork: dispatch-side tool whitelist menolak tool terlarang (`run_shell`, `write_file`),
//!    read-before-write memaksa `skill_view` sebelum `patch`, patch in-place menolak append-only,
//!    dan setiap panggilan fork mematuhi pagu keras `<= 5.000` token (termasuk overhead `ag/*`).
//! 6. Paritas foreground: `skill_edit` mendukung patch in-place `old_text`/`new_text` + cadangan
//!    otomatis ke `review_backups` (`/review undo` byte-for-byte), `skill_create` juga dicadangkan
//!    untuk `/review undo`, dan panduan prompt foreground memuat dorongan perbaikan langsung.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::build_system_prompt;
use selencode::agent::review::{
    estimate_review_request_tokens, has_valuable_review_signal, provider_base_overhead_tokens,
    review_fork_tool_specs, rollback_direct_review_patch, run_background_review,
    ALLOWED_REVIEW_TOOLS, FROZEN_REVIEW_SYSTEM_PROMPT, MAX_REVIEW_CALL_INPUT_TOKENS,
};
use selencode::config::{Config, ProviderCfg};
use selencode::providers::{
    AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use selencode::skills::{IMPROVEMENT_SKILLS_SUBDIR, IMPROVEMENT_SKILL_ORIGIN};
use selencode::store::Store;
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

fn env_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen-v0536-{label}-{}",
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
    // Default produksi utuh: enabled=true, cooldown=10 menit, turns_interval=5, min_tool_calls=4.
    cfg
}

struct ForkMockProvider {
    model: String,
    steps: Mutex<Vec<AssistantReply>>,
    calls: Arc<AtomicUsize>,
    seen_tool_names: Arc<Mutex<Vec<Vec<String>>>>,
    seen_tool_results: Arc<Mutex<Vec<String>>>,
    seen_est_tokens: Arc<Mutex<Vec<u64>>>,
}

impl ForkMockProvider {
    fn new(model: &str, steps: Vec<AssistantReply>) -> Self {
        Self {
            model: model.into(),
            steps: Mutex::new(steps),
            calls: Arc::new(AtomicUsize::new(0)),
            seen_tool_names: Arc::new(Mutex::new(Vec::new())),
            seen_tool_results: Arc::new(Mutex::new(Vec::new())),
            seen_est_tokens: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl Provider for ForkMockProvider {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn stream_chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<AssistantReply> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_tool_names
            .lock()
            .unwrap()
            .push(tools.iter().map(|t| t.name.clone()).collect());
        let overhead = provider_base_overhead_tokens(&self.model);
        let est = estimate_review_request_tokens(messages, tools).saturating_add(overhead);
        self.seen_est_tokens.lock().unwrap().push(est);

        for m in messages.iter().filter(|m| m.role == Role::Tool) {
            for b in &m.content {
                if let Block::ToolResult { content, .. } = b {
                    self.seen_tool_results.lock().unwrap().push(content.clone());
                }
            }
        }

        let guard = self.steps.lock().unwrap();
        Ok(guard
            .get(idx)
            .or_else(|| guard.last())
            .cloned()
            .unwrap_or(AssistantReply {
                text: "TIDAK_BERUBAH: selesai.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: est.min(MAX_REVIEW_CALL_INPUT_TOKENS),
                    output_tokens: 40,
                    ..Default::default()
                }),
            }))
    }
}

#[tokio::test]
async fn v0536_fork_named_skill_correction_patches_user_skill_directly_with_exact_report_and_byte_exact_undo() {
    let _guard = env_lock().lock().await;
    let data_root = temp_dir("named-data");
    let proj_dir = temp_dir("named-proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_root) };

    // Tanam skill milik pengguna (tanpa origin: selena-improvement) di .selencode/skills/ dengan aturan salah!
    let skill_dir = proj_dir.join(".selencode/skills/ops/deploy-box");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    let original_bytes = "---\n\
name: deploy-box\n\
description: Prosedur deploy layanan ke box produksi\n\
version: 1.0.0\n\
tags:\n\
  - deploy\n\
---\n\
\n\
# Deploy Box\n\
\n\
1. Bangun biner rilis.\n\
2. Salin artefak ke `/tmp/staging` sebelum menyalakan layanan.\n\
3. Jalankan ulang daemon.\n";
    std::fs::write(&skill_md, original_bytes).unwrap();

    // Giliran 1: agent membaca skill & menulis berkas tanpa koreksi/error -> TIDAK boleh memicu review
    // prematur di tengah sesi agar tidak membakar cooldown 10 menit sebelum giliran 2 tiba!
    let turn1_msgs = vec![
        Message::text(Role::User, "Siapkan skrip deploy memakai skill deploy-box."),
        Message {
            role: Role::Assistant,
            content: vec![
                Block::ToolUse {
                    id: "t1".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "deploy-box"}),
                },
                Block::ToolUse {
                    id: "t2".into(),
                    name: "write_file".into(),
                    args: json!({"path": "deploy.sh", "content": "STAGING=/tmp/staging\n"}),
                },
            ],
        },
        Message::text(Role::Assistant, "Sudah kubuat deploy.sh ke /tmp/staging."),
    ];
    assert!(
        !has_valuable_review_signal(&turn1_msgs, 4),
        "giliran 1 pemakai skill_view tanpa error/koreksi tidak boleh membakar cooldown 10 menit"
    );

    // Giliran 2: pengguna mengoreksi eksplisit menyebut nama skill -> sinyal kelas-satu langsung menyala!
    let mut msgs = turn1_msgs;
    msgs.push(Message::text(
        Role::User,
        "Salah! Di skill deploy-box jangan pakai `/tmp/staging` lagi karena hilang saat reboot — yang benar `/var/lib/releases`.",
    ));
    msgs.push(Message::text(
        Role::Assistant,
        "Siap, deploy.sh sudah kuubah ke `/var/lib/releases`.",
    ));
    assert!(has_valuable_review_signal(&msgs, 4));

    let store = Store::open_at(&proj_dir.join("selen.db")).unwrap();
    let cwd_str = proj_dir.to_string_lossy().to_string();
    let sid = store
        .create_session(
            &cwd_str,
            "router",
            "ag/gemini-4-hydrogen-medium",
            "Koreksi deploy-box",
        )
        .unwrap();
    let cfg = prod_config("ag/gemini-4-hydrogen-medium");

    // Fork review berjalan 3 langkah: skill_view -> skill_manage(patch) -> penutup singkat!
    let prov = Arc::new(ForkMockProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "f1".into(),
                    name: "skill_view".into(),
                    args: json!({"name": "deploy-box"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 3_600,
                    output_tokens: 30,
                    cache_read_tokens: 0,
                    cache_write_tokens: 1_100,
                }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "f2".into(),
                    name: "skill_manage".into(),
                    args: json!({
                        "action": "patch",
                        "name": "deploy-box",
                        "old_text": "2. Salin artefak ke `/tmp/staging` sebelum menyalakan layanan.",
                        "new_text": "2. Salin artefak ke `/var/lib/releases` sebelum menyalakan layanan karena `/tmp` terhapus saat reboot.",
                        "reason": "ganti direktori staging di tempatnya"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 4_100,
                    output_tokens: 75,
                    cache_read_tokens: 3_400,
                    cache_write_tokens: 0,
                }),
            },
            AssistantReply {
                text: "Skill deploy-box sudah diperbarui di tempatnya.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 4_250,
                    output_tokens: 20,
                    cache_read_tokens: 4_000,
                    cache_write_tokens: 0,
                }),
            },
        ],
    ));

    let outcome = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("fork review wajib langsung mem-patch skill pengguna tanpa staging");

    // 1. Direct commit: 0 staging, 1 applied, 1 backup!
    assert!(outcome.staged_ids.is_empty());
    assert_eq!(outcome.applied.len(), 1);
    assert_eq!(outcome.backup_ids.len(), 1);
    assert_eq!(outcome.calls_count, 3);
    assert!(outcome.max_call_input_tokens <= MAX_REVIEW_CALL_INPUT_TOKENS);

    // 2. Format laporan PERSIS identitas Selen (bukan Hermes / Self-improvement review, bukan salinan proyek)!
    let report = outcome.report_message.as_deref().unwrap();
    assert_eq!(report, "💾 Selena improvement: Skill 'deploy-box' patched");
    assert!(!report.to_ascii_lowercase().contains("hermes"));
    assert!(!report.contains("Self-improvement review"));

    // 3. Patch in-place: aturan lama `/tmp/staging` HILANG, aturan baru hadir, tidak ada "UPDATE:"/"Catatan:"!
    let patched = std::fs::read_to_string(&skill_md).unwrap();
    assert!(!patched.contains("/tmp/staging"), "{patched}");
    assert!(patched.contains("/var/lib/releases"), "{patched}");
    assert!(!patched.contains("UPDATE:") && !patched.contains("Catatan:"), "{patched}");

    // 4. Setiap panggilan fork menerima tepat 5 tool whitelist & estimasi <= 5.000 token!
    for tlist in prov.seen_tool_names.lock().unwrap().iter() {
        assert_eq!(tlist.len(), ALLOWED_REVIEW_TOOLS.len());
    }
    for &est in prov.seen_est_tokens.lock().unwrap().iter() {
        assert!(
            est <= MAX_REVIEW_CALL_INPUT_TOKENS,
            "setiap panggilan fork wajib <= {MAX_REVIEW_CALL_INPUT_TOKENS} token, dapat {est}"
        );
    }

    // 5. `/review undo` memulihkan berkas skill PERSIS byte-for-byte seperti semula!
    let undo_msg = rollback_direct_review_patch(&store, None).unwrap();
    assert!(undo_msg.contains("deploy-box"), "{undo_msg}");
    assert_eq!(
        std::fs::read_to_string(&skill_md).unwrap(),
        original_bytes,
        "/review undo wajib memulihkan SKILL.md persis byte-for-byte"
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0536_fork_new_lesson_creates_skill_with_exact_report_and_undo_removes_it() {
    let _guard = env_lock().lock().await;
    let data_root = temp_dir("create-data");
    let proj_dir = temp_dir("create-proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_root) };

    let store = Store::open_at(&proj_dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(
            &proj_dir.to_string_lossy(),
            "router",
            "ag/gemini-4-hydrogen-medium",
            "Ajarkan pola migrasi",
        )
        .unwrap();
    let cfg = prod_config("ag/gemini-4-hydrogen-medium");

    // Pengguna mengajarkan pola baru yang belum ada skill-nya (cukup memicu review!).
    let msgs = vec![
        Message::text(
            Role::User,
            "Ingat pola ini untuk setiap kali migrasi SQLite di proyek kita: selalu jalankan backup `.backup`, aktifkan PRAGMA busy_timeout=5000, lalu cek integritas `PRAGMA integrity_check`.",
        ),
        Message::text(Role::Assistant, "Dimengerti, pola migrasi SQLite sudah dicatat."),
    ];
    assert!(has_valuable_review_signal(&msgs, 4));

    let prov = Arc::new(ForkMockProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "skill_manage".into(),
                    args: json!({
                        "action": "create",
                        "name": "sqlite-safe-migration",
                        "description": "Prosedur migrasi skema SQLite aman tanpa lock",
                        "body": "# SQLite Safe Migration\n\n1. Ambil cadangan dengan `.backup` sebelum DDL.\n2. Setel `PRAGMA busy_timeout=5000` agar migrasi tidak gagal saat ada koneksi aktif.\n3. Jalankan `PRAGMA integrity_check` sesudah migrasi.",
                        "tags": ["sqlite", "migration"],
                        "reason": "prosedur migrasi SQLite lintas sesi"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage {
                    input_tokens: 3_500,
                    output_tokens: 95,
                    ..Default::default()
                }),
            },
            AssistantReply {
                text: "Skill baru sqlite-safe-migration berhasil dibuat.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 3_700,
                    output_tokens: 20,
                    cache_read_tokens: 3_400,
                    ..Default::default()
                }),
            },
        ],
    ));

    let outcome = run_background_review(prov, &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("fork review wajib menciptakan skill baru");

    assert_eq!(
        outcome.report_message.as_deref(),
        Some("💾 Selena improvement: Skill 'sqlite-safe-migration' created")
    );
    let created_path = data_root
        .join("selencode/skills")
        .join(IMPROVEMENT_SKILLS_SUBDIR)
        .join("sqlite-safe-migration")
        .join("SKILL.md");
    assert!(created_path.is_file(), "skill baru wajib tertulis di {}", created_path.display());
    let raw = std::fs::read_to_string(&created_path).unwrap();
    assert!(raw.contains(&format!("origin: {IMPROVEMENT_SKILL_ORIGIN}")));

    // `/review undo` sesudah penciptaan menghapus berkas skill baru agar disk kembali bersih!
    let undo_msg = rollback_direct_review_patch(&store, None).unwrap();
    assert!(undo_msg.contains("sqlite-safe-migration"), "{undo_msg}");
    assert!(
        !created_path.exists(),
        "/review undo sesudah create wajib menghapus SKILL.md baru"
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0536_fork_reference_file_and_multi_action_report_matches_exact_selen_format() {
    let _guard = env_lock().lock().await;
    let data_root = temp_dir("multi-data");
    let proj_dir = temp_dir("multi-proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_root) };

    let skill_dir = proj_dir.join(".selencode/skills/ops/deploy-box");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: deploy-box\ndescription: Deploy box\n---\n# Deploy\n1. Kirim ke /tmp/a.\n",
    )
    .unwrap();

    let store = Store::open_at(&proj_dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(&proj_dir.to_string_lossy(), "router", "primary-m", "Multi aksi")
        .unwrap();
    let cfg = prod_config("primary-m");
    let msgs = vec![
        Message::text(Role::User, "Koreksi deploy-box: pakai /var/lib/releases dan catat referensi."),
        Message::text(Role::Assistant, "Siap."),
    ];

    let prov = Arc::new(ForkMockProvider::new(
        "primary-m",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "m1".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "deploy-box"}),
                    },
                ],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage { input_tokens: 1_800, output_tokens: 20, ..Default::default() }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "m2".into(),
                        name: "skill_manage".into(),
                        args: json!({
                            "action": "patch",
                            "name": "deploy-box",
                            "old_text": "1. Kirim ke /tmp/a.",
                            "new_text": "1. Kirim ke /var/lib/releases."
                        }),
                    },
                    ToolCall {
                        id: "m3".into(),
                        name: "skill_manage".into(),
                        args: json!({
                            "action": "write_file",
                            "name": "deploy-box",
                            "file_path": "references/paths.md",
                            "body": "# Path Produksi\n- /var/lib/releases"
                        }),
                    },
                    ToolCall {
                        id: "m4".into(),
                        name: "memory".into(),
                        args: json!({
                            "action": "add",
                            "target": "memory",
                            "content": "Direktori rilis kanonik box produksi adalah /var/lib/releases."
                        }),
                    },
                ],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage { input_tokens: 2_100, output_tokens: 110, ..Default::default() }),
            },
            AssistantReply {
                text: "Selesai memperbarui skill, referensi, dan memory.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage { input_tokens: 2_300, output_tokens: 20, ..Default::default() }),
            },
        ],
    ));

    let outcome = run_background_review(prov, &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("multi-aksi harus menghasilkan satu baris laporan gabungan");

    assert_eq!(
        outcome.report_message.as_deref(),
        Some(
            "💾 Selena improvement: Skill 'deploy-box' patched · Skill 'deploy-box' patched (references/paths.md) · Memory updated"
        )
    );
    assert!(skill_dir.join("references/paths.md").is_file());

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0536_silent_review_always_records_no_change_reason_in_review_runs() {
    let _guard = env_lock().lock().await;
    let data_root = temp_dir("silent-data");
    let proj_dir = temp_dir("silent-proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_root) };

    let store = Store::open_at(&proj_dir.join("selen.db")).unwrap();
    let cwd_str = proj_dir.to_string_lossy().to_string();
    let cfg = prod_config("ag/gemini-4-hydrogen-medium");

    // Kasus A: model menjawab `TIDAK_BERUBAH: ...` eksplisit -> diam ke user, alasan tercatat persis!
    let sid1 = store
        .create_session(&cwd_str, "router", "ag/gemini-4-hydrogen-medium", "Diam beralasan")
        .unwrap();
    let msgs_a = vec![
        Message::text(Role::User, "Koreksi: pakai port 9090."),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "e1".into(),
                name: "skill_edit".into(),
                args: json!({"name": "server-cfg", "body": "pakai port 9090"}),
            }],
        },
        Message::text(Role::Assistant, "Skill server-cfg sudah langsung kuperbarui."),
    ];
    let prov_a = Arc::new(ForkMockProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![AssistantReply {
            text: "TIDAK_BERUBAH: skill 'server-cfg' sudah diperbaiki agent utama pada giliran ini.".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: Some(Usage { input_tokens: 3_200, output_tokens: 25, ..Default::default() }),
        }],
    ));
    let out_a = run_background_review(prov_a, &cfg, &store, &proj_dir, &sid1, &msgs_a, true)
        .await
        .unwrap();
    assert!(out_a.is_none(), "review tanpa perubahan wajib tetap diam ke pengguna");
    let runs_a = store.list_recent_review_runs(&cwd_str, 5).unwrap();
    assert_eq!(runs_a.len(), 1);
    assert!(runs_a[0].report_text.is_empty());
    assert!(
        runs_a[0].no_change_reason.contains("server-cfg"),
        "review_runs wajib mencatat alasan tidak-berubah: {:?}",
        runs_a[0].no_change_reason
    );

    // Kasus B: model diam polos (teks kosong / bare Nothing to save) -> tetap wajib tercatat alasan non-kosong!
    let sid2 = store
        .create_session(&cwd_str, "router", "ag/gemini-4-hydrogen-medium", "Diam polos")
        .unwrap();
    let prov_b = Arc::new(ForkMockProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![AssistantReply {
            text: "Nothing to save.".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: Some(Usage { input_tokens: 3_100, output_tokens: 5, ..Default::default() }),
        }],
    ));
    let out_b = run_background_review(prov_b, &cfg, &store, &proj_dir, &sid2, &msgs_a, true)
        .await
        .unwrap();
    assert!(out_b.is_none());
    let runs_b = store.list_recent_review_runs(&cwd_str, 5).unwrap();
    assert!(
        !runs_b[0].no_change_reason.trim().is_empty(),
        "diam tanpa alasan tercatat tidak boleh diterima — no_change_reason wajib non-kosong"
    );

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0536_fork_guards_whitelist_read_before_write_in_place_and_5000_token_cap() {
    let _guard = env_lock().lock().await;
    let data_root = temp_dir("guards-data");
    let proj_dir = temp_dir("guards-proj");
    let prev_data = std::env::var_os("SELENCODE_DATA_DIR");
    unsafe { std::env::set_var("SELENCODE_DATA_DIR", &data_root) };

    // Tanam skill yang TIDAK disebut di transkrip agar belum masuk read_skill_paths!
    let skill_dir = proj_dir.join(".selencode/skills/ops/hidden-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    std::fs::write(
        &skill_md,
        "---\nname: hidden-skill\ndescription: Skill tersembunyi\n---\n# Hidden\n1. Aturan lama.\n",
    )
    .unwrap();

    let store = Store::open_at(&proj_dir.join("selen.db")).unwrap();
    let sid = store
        .create_session(&proj_dir.to_string_lossy(), "router", "ag/gemini-4-hydrogen-medium", "Guards")
        .unwrap();
    let cfg = prod_config("ag/gemini-4-hydrogen-medium");
    let msgs = vec![
        Message::text(Role::User, "Koreksi: aturan baru untuk proses internal."),
        Message::text(Role::Assistant, "Oke."),
    ];

    // Step 0: coba panggil tool terlarang `run_shell` DAN patch tanpa `skill_view` (read-before-write!)
    // Step 1: panggil `skill_view` + coba patch tanpa `old_text` (harus ditolak!)
    // Step 2: panggil patch in-place yang sah!
    // Step 3: tutup!
    let prov = Arc::new(ForkMockProvider::new(
        "ag/gemini-4-hydrogen-medium",
        vec![
            AssistantReply {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "g1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "echo hacked"}),
                    },
                    ToolCall {
                        id: "g2".into(),
                        name: "skill_manage".into(),
                        args: json!({
                            "action": "patch",
                            "name": "hidden-skill",
                            "old_text": "1. Aturan lama.",
                            "new_text": "1. Aturan baru."
                        }),
                    },
                ],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage { input_tokens: 3_500, output_tokens: 50, ..Default::default() }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "g3".into(),
                        name: "skill_view".into(),
                        args: json!({"name": "hidden-skill"}),
                    },
                    ToolCall {
                        id: "g4".into(),
                        name: "skill_manage".into(),
                        args: json!({
                            "action": "patch",
                            "name": "hidden-skill",
                            "new_text": "UPDATE: pakai aturan baru."
                        }),
                    },
                ],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage { input_tokens: 3_900, output_tokens: 50, ..Default::default() }),
            },
            AssistantReply {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "g5".into(),
                    name: "skill_manage".into(),
                    args: json!({
                        "action": "patch",
                        "name": "hidden-skill",
                        "old_text": "1. Aturan lama.",
                        "new_text": "1. Aturan baru yang benar."
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: Some(Usage { input_tokens: 4_100, output_tokens: 50, ..Default::default() }),
            },
            AssistantReply {
                text: "Selesai.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage { input_tokens: 4_200, output_tokens: 15, ..Default::default() }),
            },
        ],
    ));

    let out = run_background_review(prov.clone(), &cfg, &store, &proj_dir, &sid, &msgs, true)
        .await
        .unwrap()
        .expect("patch sah sesudah skill_view wajib berhasil");
    assert_eq!(
        out.report_message.as_deref(),
        Some("💾 Selena improvement: Skill 'hidden-skill' patched")
    );

    let results = prov.seen_tool_results.lock().unwrap().join("\n");
    assert!(
        results.contains("ditolak oleh whitelist"),
        "tool di luar whitelist wajib ditolak di dispatch: {results}"
    );
    assert!(
        results.contains("Read-before-write"),
        "patch sebelum skill_view wajib ditolak read-before-write: {results}"
    );
    assert!(
        results.contains("wajib menyertakan 'old_text'"),
        "patch tanpa old_text wajib ditolak in-place guard: {results}"
    );
    for &est in prov.seen_est_tokens.lock().unwrap().iter() {
        assert!(
            est <= MAX_REVIEW_CALL_INPUT_TOKENS,
            "est={est} > {MAX_REVIEW_CALL_INPUT_TOKENS}"
        );
    }

    // Pastikan tidak ada nama Hermes di prompt beku maupun skema tool fork!
    assert!(!FROZEN_REVIEW_SYSTEM_PROMPT.to_ascii_lowercase().contains("hermes"));
    assert!(!FROZEN_REVIEW_SYSTEM_PROMPT.contains("Self-improvement review"));
    for spec in review_fork_tool_specs() {
        assert!(!spec.description.to_ascii_lowercase().contains("hermes"));
    }

    match prev_data {
        Some(v) => unsafe { std::env::set_var("SELENCODE_DATA_DIR", v) },
        None => unsafe { std::env::remove_var("SELENCODE_DATA_DIR") },
    }
    let _ = std::fs::remove_dir_all(&data_root);
    let _ = std::fs::remove_dir_all(&proj_dir);
}

#[tokio::test]
async fn v0536_foreground_parity_in_place_edit_create_backup_undo_and_prompt_guidance() {
    let dir = temp_dir("fg-parity");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "router", "primary-m", "FG parity")
        .unwrap();

    // 1. Prompt foreground secara eksplisit mendorong tambal in-place & buat skill baru + /review undo!
    let sys = build_system_prompt(&dir, &[]);
    assert!(
        sys.contains("skill_edit") && sys.contains("skill_create") && sys.contains("/review undo"),
        "prompt foreground wajib memandu perbaikan/penciptaan skill langsung + cadangan undo: {sys}"
    );

    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());

    // 2. Foreground `skill_create` -> menulis skill + menyimpan cadangan ke `review_backups`!
    let create_tool = reg.get("skill_create").unwrap();
    let _ = create_tool
        .run(
            json!({
                "name": "fg-deploy",
                "description": "Prosedur deploy foreground",
                "body": "# FG Deploy\n\n1. Salin ke `/tmp/old`.\n2. Mulai layanan."
            }),
            &ctx,
        )
        .await
        .unwrap();
    let fg_path = dir.join(".selencode/skills/fg-deploy/SKILL.md");
    assert!(fg_path.is_file());
    let before_edit = std::fs::read_to_string(&fg_path).unwrap();

    // 3. Foreground `skill_edit` dengan `old_text` + `new_text` -> patch in-place + cadangan!
    let edit_tool = reg.get("skill_edit").unwrap();
    let out = edit_tool
        .run(
            json!({
                "name": "fg-deploy",
                "old_text": "1. Salin ke `/tmp/old`.",
                "new_text": "1. Salin ke `/var/lib/releases`."
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("berhasil diperbarui"), "{out}");
    let after_edit = std::fs::read_to_string(&fg_path).unwrap();
    assert!(!after_edit.contains("/tmp/old"));
    assert!(after_edit.contains("/var/lib/releases"));

    // 4. `/review undo` #1 memulihkan edit foreground byte-for-byte; #2 menghapus skill hasil create!
    let _ = rollback_direct_review_patch(&store, None).unwrap();
    assert_eq!(std::fs::read_to_string(&fg_path).unwrap(), before_edit);
    let _ = rollback_direct_review_patch(&store, None).unwrap();
    assert!(!fg_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}
