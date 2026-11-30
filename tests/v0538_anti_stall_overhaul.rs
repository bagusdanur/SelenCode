//! Pengujian Rombak Total Anti-Macet (v0.5.38) berbasis rekaman nyata sesi produksi box
//! `c5c312cc-63b2-4dbe-b7e0-ae48c94f6163` (30 Nov 2026):
//! 1. Replay Fixture T28 (17:07 WIB, msg 3256–3259): 5× `read_file` paralel ditolak gerbang folder
//!    tidak boleh terhitung stagnasi dan tidak boleh membunuh giliran.
//! 2. Replay Fixture T30 (17:18 WIB, msg 3348–3353): giliran campuran 57 aksi sukses + 1× baca spillover
//!    + 4× `edit_file` paralel gagal pada `selen.ts`/`selenConfig.ts`/`sessionStore.ts`/`selenBridge.ts`
//!    tidak boleh divonis stagnasi, tidak ada tuduhan palsu "argumen identik", spillover sesi aktif
//!    terbaca (sesi lain ditolak), `read_file` tidak di-spill paksa, dan model pulih dalam 1 langkah.
//! 3. Replay Fixture T32 (17:35 WIB, msg 3545–3547): 4× `edit_file` paralel komponen Web UI +
//!    perlindungan `read_file` giliran aktif terhadap pruning intra-turn (Hermes `_keep_running_turn`).
//! 4. Port penuh Hermes `fuzzy_match.py` (10 strategi, kupas gutter `N|`, `already_applied`,
//!    `find_closest_lines` char-level dengan visualisasi tab/spasi `→`/`·`, dan pesan galat mengajar).
//! 5. Rem buntu sungguhan (hanya berhenti pada >= 6 ronde penuh berturut-turut tanpa kemajuan) +
//!    pagu perjalanan subagent (`CHILD_MAX_STEPS = 30`, `WORKER_MAX_STEPS = 50`) + regresi token awal.

use async_trait::async_trait;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt,
    proactive_prune_context_with_archive_protecting_turn,
    prune_old_tool_results_with_archive_protecting_turn, session_archive_dir,
};
use selencode::agent::corrector::{
    is_harness_gate_denial, LoopGuard, LoopWarning, MAX_NO_PROGRESS_ROUNDS,
};
use selencode::agent::r#loop::run_turn_with_mode;
use selencode::agent::plan::TurnMode;
use selencode::agent::subagent::{CHILD_MAX_STEPS, WORKER_MAX_STEPS};
use selencode::providers::{AssistantReply, Block, Message, Provider, Role, StreamEvent, ToolCall, ToolSpec};
use selencode::tools::file::{find_closest_lines, fuzzy_find_and_replace};
use selencode::tools::toolsets::{active_tool_specs_for_turn, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "selencode_v0538_{}_{}_{}",
        tag,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct ScriptedProvider {
    model: String,
    steps: Vec<AssistantReply>,
    idx: AtomicUsize,
    seen_tool_results: Arc<Mutex<Vec<String>>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<AssistantReply>) -> Self {
        Self {
            model: "mock-v0538".to_string(),
            steps,
            idx: AtomicUsize::new(0),
            seen_tool_results: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn stream_chat(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
        _tx: mpsc::Sender<StreamEvent>,
    ) -> anyhow::Result<AssistantReply> {
        if let Some(last_tool_msg) = messages.iter().rev().find(|m| m.role == Role::Tool) {
            let mut batch = Vec::new();
            for b in &last_tool_msg.content {
                if let Block::ToolResult { content, .. } = b {
                    batch.push(content.clone());
                }
            }
            self.seen_tool_results
                .lock()
                .unwrap()
                .push(batch.join("\n===SEP===\n"));
        }
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        Ok(self.steps.get(i).cloned().unwrap_or_else(|| AssistantReply {
            text: "Selesai.".to_string(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".to_string()),
            usage: None,
        }))
    }
}

// =========================================================================
// REPLAY 1 — FIXTURE T28 (c5c312cc, 30 Nov 17:07 WIB, msg 3256–3259):
// 5× `read_file` paralel ditolak gerbang folder TIDAK BOLEH membunuh giliran!
// =========================================================================

#[tokio::test]
async fn replay_t28_five_parallel_folder_denials_never_trigger_stagnation_brake() {
    let cwd = temp_dir("t28-session-cwd");
    let external = temp_dir("t28-selen-webui");
    std::fs::create_dir_all(external.join("src/lib/components")).unwrap();
    for rel in [
        "src/app.css",
        "src/lib/i18n.ts",
        "src/lib/modelFormat.ts",
        "src/lib/components/Sidebar.svelte",
        "src/lib/components/StatusBar.svelte",
    ] {
        std::fs::write(external.join(rel), format!("// {rel}\n")).unwrap();
    }
    std::fs::write(cwd.join("README.md"), "# SelenCode\n").unwrap();

    // Persis pola T28: langkah 0 kirim 5 `read_file` paralel ke folder di luar `cwd` (ditolak gerbang),
    // langkah 1 model melihat pesan galat & membaca berkas lokal yang sah, lalu menutup bersih!
    let prov = Arc::new(ScriptedProvider::new(vec![
        AssistantReply {
            text: String::new(),
            tool_calls: vec![
                ToolCall { id: "c1".into(), name: "read_file".into(), args: json!({"path": external.join("src/app.css").to_string_lossy()}) },
                ToolCall { id: "c2".into(), name: "read_file".into(), args: json!({"path": external.join("src/lib/i18n.ts").to_string_lossy()}) },
                ToolCall { id: "c3".into(), name: "read_file".into(), args: json!({"path": external.join("src/lib/modelFormat.ts").to_string_lossy()}) },
                ToolCall { id: "c4".into(), name: "read_file".into(), args: json!({"path": external.join("src/lib/components/Sidebar.svelte").to_string_lossy()}) },
                ToolCall { id: "c5".into(), name: "read_file".into(), args: json!({"path": external.join("src/lib/components/StatusBar.svelte").to_string_lossy()}) },
            ],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c6".into(),
                name: "read_file".into(),
                args: json!({"path": "README.md"}),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: "Berhasil pulih dari penolakan gerbang folder tanpa mati oleh rem stagnasi.".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
        },
    ]));

    let reg = default_registry();
    let mut ctx = Ctx::new(cwd.clone(), true);
    ctx.guard.enabled = true;
    let mut msgs = Vec::new();

    let (reply, _) = run_turn_with_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Selesaikan dalam sekali run kerjakan",
        0, // unlimited (default produksi)
        TurnMode::Execute,
        None,
    )
    .await
    .unwrap();

    // Wajib sampai langkah 3 (tidak mati di langkah 1 seperti binary lama v0.5.37!)
    assert_eq!(prov.idx.load(Ordering::SeqCst), 3, "giliran wajib lanjut sesudah 5 penolakan gerbang");
    assert!(reply.contains("Berhasil pulih"), "balasan akhir salah: {reply}");
    assert!(!reply.contains("pagu langkah habis"), "tidak boleh ada vonis pagu langkah habis: {reply}");

    let seen = prov.seen_tool_results.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(
        seen[0].contains("/workspace add"),
        "pesan penolakan gerbang wajib mengajar cara deklarasi workspace: {}",
        seen[0]
    );
    assert!(
        !seen[0].contains("Deteksi Stagnasi") && !seen[0].contains("argumen identik"),
        "5 penolakan gerbang paralel tidak boleh memicu alarm stagnasi / argumen identik: {}",
        seen[0]
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&external);
}

// =========================================================================
// REPLAY 2 — FIXTURE T30 (c5c312cc, 30 Nov 17:18 WIB, msg 3348–3353):
// Giliran campuran 57 sukses + 5 gagal (1 spillover + 4 edit_file paralel)
// TIDAK BOLEH divonis stagnasi; spillover sesi aktif terbaca (sesi lain ditolak);
// edit_file 1 baris gagal memberi baris segar terdekat & pulih dalam 1 langkah!
// =========================================================================

#[tokio::test]
async fn replay_t30_mixed_57_ok_5_err_spillover_isolation_and_one_step_recovery() {
    // 2a. Uji LoopGuard persis komposisi T30: 57 sukses lalu 1 batch (1 spillover denial + 4 edit_file gagal)
    let mut lg = LoopGuard::with_default_guards();
    for i in 0..57 {
        lg.begin_round();
        let w = lg.record_with_result(
            "read_file",
            &json!({"path": format!("src/file_{i}.ts")}),
            "export const ok = true;",
            false,
        );
        lg.finish_round();
        assert_eq!(w, LoopWarning::None);
    }
    lg.begin_round();
    assert_eq!(
        lg.record_with_result(
            "read_file",
            &json!({"path": "/data/home/.local/share/selencode/spillover/c5c312cc/x.txt"}),
            "ERROR: path '/data/home/.local/share/selencode/spillover/c5c312cc/x.txt' ditolak: di luar folder project",
            true,
        ),
        LoopWarning::None
    );
    for (p, old) in [
        ("src/lib/types/selen.ts", "export type ApprovalPolicy = 'ask' | 'auto' | 'plan';"),
        ("src/lib/server/selenConfig.ts", "if (!hasActive) { models.push({ id: activeModel }); }"),
        ("src/lib/server/sessionStore.ts", "startedAt: row.created_at ? row.created_at * 1000 : Date.now(),"),
        ("src/lib/server/selenBridge.ts", "if (prev !== sig) { emittedToolSigs.set(ev.id, sig); }"),
    ] {
        let w = lg.record_with_result(
            "edit_file",
            &json!({"path": p, "old": old, "new": "// updated"}),
            &format!("ERROR: 'old' tidak ditemukan di {p}"),
            true,
        );
        // 4 berkas BERBEDA tidak boleh pernah memicu tuduhan bohong "argumen identik"!
        assert_eq!(w, LoopWarning::None, "berkas berbeda ({p}) tidak boleh memicu warning palsu");
    }
    lg.finish_round();
    assert!(
        !lg.is_stagnated(),
        "giliran campuran 57 sukses + 1 batch 5 gagal HARAM divonis stagnasi!"
    );
    assert_eq!(lg.no_progress_rounds(), 1);

    // 2b. Spillover sesi aktif terbaca `read_file`, sedangkan spillover sesi LAIN ditolak keras!
    let cwd = temp_dir("t30-spill-cwd");
    let active_sid = format!("v0538_active_{}", uuid::Uuid::new_v4().simple());
    let other_sid = format!("v0538_other_{}", uuid::Uuid::new_v4().simple());
    let active_spill_dir = session_archive_dir("spillover", &active_sid);
    let other_spill_dir = session_archive_dir("spillover", &other_sid);
    std::fs::create_dir_all(&active_spill_dir).unwrap();
    std::fs::create_dir_all(&other_spill_dir).unwrap();
    let active_spill_file = active_spill_dir.join("run_shell_call_1.txt");
    let other_spill_file = other_spill_dir.join("run_shell_call_secret.txt");
    std::fs::write(&active_spill_file, "BARIS_ARSIP_SESI_AKTIF_OK\n").unwrap();
    std::fs::write(&other_spill_file, "RAHASIA_SESI_LAIN\n").unwrap();

    let mut ctx = Ctx::new(cwd.clone(), true);
    ctx.session_id = Some(active_sid.clone());
    let reg = default_registry();

    let own_out = reg
        .get("read_file")
        .unwrap()
        .run(json!({"path": active_spill_file.to_string_lossy()}), &ctx)
        .await
        .expect("read_file wajib bisa membaca spillover milik sesi aktif");
    assert!(own_out.contains("BARIS_ARSIP_SESI_AKTIF_OK"), "{own_out}");

    let other_err = reg
        .get("read_file")
        .unwrap()
        .run(json!({"path": other_spill_file.to_string_lossy()}), &ctx)
        .await
        .expect_err("read_file wajib MENOLAK spillover milik sesi lain!");
    assert!(
        other_err.to_string().contains("milik sesi lain"),
        "pesan penolakan sesi lain kurang jelas: {other_err}"
    );
    // Tulis ke spillover sesi aktif juga tetap ditolak (read-only only!)
    assert!(
        reg.get("write_file")
            .unwrap()
            .run(
                json!({"path": active_spill_file.to_string_lossy(), "content": "hack"}),
                &ctx
            )
            .await
            .is_err(),
        "write_file ke folder spillover tetap harus ditolak!"
    );

    // 2c. Replay persis kegagalan #01 T30 (`selen.ts` 1 baris: `ApprovalPolicy` vs `ApprovalMode`):
    // dulu `closest_window_hint` mengembalikan None (0% hint!); sekarang wajib menunjukkan baris 4 segar
    // sehingga model pulih dalam 1 langkah!
    let selen_ts = cwd.join("selen.ts");
    std::fs::write(
        &selen_ts,
        "// types\nexport type ApprovalMode = 'interactive' | 'auto';\nexport type ApprovalDecision = 'approve' | 'approve_all' | 'deny';\n",
    )
    .unwrap();
    let prov = Arc::new(ScriptedProvider::new(vec![
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "e1".into(),
                name: "edit_file".into(),
                args: json!({
                    "path": "selen.ts",
                    "old": "export type ApprovalPolicy = 'ask' | 'auto' | 'plan';",
                    "new": "export type ApprovalMode = 'interactive' | 'auto' | 'plan';"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "e2".into(),
                name: "edit_file".into(),
                args: json!({
                    "path": "selen.ts",
                    "old": "export type ApprovalMode = 'interactive' | 'auto';",
                    "new": "export type ApprovalMode = 'interactive' | 'auto' | 'plan';"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: "Pulih dalam 1 langkah berkat petunjuk baris segar.".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
        },
    ]));
    let mut msgs = Vec::new();
    let (reply, _) = run_turn_with_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Tambahkan mode plan pada selen.ts",
        0,
        TurnMode::Execute,
        None,
    )
    .await
    .unwrap();
    assert!(reply.contains("Pulih dalam 1 langkah"));
    let seen = prov.seen_tool_results.lock().unwrap();
    assert!(
        seen[0].contains("Maksudmu baris") && seen[0].contains("export type ApprovalMode"),
        "galat 1 baris `edit_file` wajib menampilkan baris segar terdekat: {}",
        seen[0]
    );
    assert!(std::fs::read_to_string(&selen_ts).unwrap().contains("'plan'"));

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&active_spill_dir);
    let _ = std::fs::remove_dir_all(&other_spill_dir);
}

// =========================================================================
// REPLAY 3 — FIXTURE T32 (c5c312cc, 30 Nov 17:35 WIB, msg 3545–3547):
// 4× `edit_file` paralel komponen Web UI + akar kontradiksi kompresi-vs-ketepatan:
// (a) `read_file` giliran aktif TIDAK diringkas oleh pruning intra-turn,
// (b) `read_file` 2–3 KB TIDAK di-spillover paksa saat `turn_budget` penuh,
// (c) 4× `edit_file` paralel gagal dalam 1 ronde TIDAK membunuh giliran & memberi baris segar!
// =========================================================================

#[tokio::test]
async fn replay_t32_active_turn_read_file_protected_and_four_parallel_edit_failures_recover() {
    let cwd = temp_dir("t32-webui");
    let archive_dir = cwd.join(".prune_archive");

    // 3a. Bukti langsung akar kontradiksi kompresi-vs-ketepatan hilang:
    // `read_file` pada giliran aktif (`idx >= active_turn_start`) TIDAK diringkas baik oleh
    // `prune_old_tool_results_with_archive_protecting_turn` maupun `proactive_prune_context_with_archive_protecting_turn`,
    // sedangkan `run_shell` lama tetap boleh diringkas!
    let big_read = format!("export function formatRelativeTime(iso: string) {{\n{}\n}}\n", "  const x = 1;\n".repeat(45));
    let big_shell = format!("shell output line\n{}", "stdout payload\n".repeat(80));
    let mut msgs_prune = vec![
        Message::text(Role::System, "Kamu Selena"),
        Message::text(Role::User, "Giliran lama"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "old_sh".into(), name: "run_shell".into(), args: json!({"command": "npm test"}) }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult { id: "old_sh".into(), content: big_shell.clone(), is_error: false }],
        },
        Message::text(Role::Assistant, "Oke giliran lama selesai."),
        // idx = 5: awal giliran AKTIF
        Message::text(Role::User, "Kerjakan yang belum selesai"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "cur_rf".into(), name: "read_file".into(), args: json!({"path": "Sidebar.svelte"}) }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult { id: "cur_rf".into(), content: big_read.clone(), is_error: false }],
        },
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "cur_sh".into(), name: "run_shell".into(), args: json!({"command": "echo ok"}) }],
        },
        Message {
            role: Role::Tool,
            content: vec![Block::ToolResult { id: "cur_sh".into(), content: "exit code: 0\nok".into(), is_error: false }],
        },
        Message::text(Role::Assistant, "Menganalisis komponen..."),
        Message::text(Role::User, "lanjut"),
    ];
    let active_turn_start = 5usize;
    let pruned_n = prune_old_tool_results_with_archive_protecting_turn(
        &mut msgs_prune,
        &archive_dir,
        2,
        Some(active_turn_start),
    );
    assert!(pruned_n >= 1, "hasil `run_shell` lama tetap harus bisa dipangkas");
    // Hasil `read_file` di idx 7 (>= active_turn_start=5) WAJIB tetap 100% utuh!
    let rf_text = match &msgs_prune[7].content[0] {
        Block::ToolResult { content, .. } => content.as_str(),
        _ => panic!("expected tool result"),
    };
    assert_eq!(rf_text, big_read, "hasil `read_file` giliran aktif dilarang diringkas!");

    // Proactive prune juga melindungi `read_file` giliran aktif!
    let _ = proactive_prune_context_with_archive_protecting_turn(
        &mut msgs_prune,
        &archive_dir,
        50_000,
        1_000,
        1,
        2,
        false,
        Some(active_turn_start),
    );
    let rf_text2 = match &msgs_prune[7].content[0] {
        Block::ToolResult { content, .. } => content.as_str(),
        _ => panic!("expected tool result"),
    };
    assert_eq!(rf_text2, big_read, "proactive prune dilarang meringkas `read_file` giliran aktif!");

    // 3b. Replay persis 4× `edit_file` paralel T32 (ApprovalDialog, ImprovementBanner, Sidebar ×2):
    std::fs::write(
        cwd.join("ApprovalDialog.svelte"),
        "<button\n\tonclick={() => onDecide('approve_all')}\n>Allow</button>\n",
    )
    .unwrap();
    std::fs::write(
        cwd.join("ImprovementBanner.svelte"),
        "<script>\n\tlet showBanner = $derived(!dismissed && status !== null && (!status.available || status.bridgeMode === 'unavailable'));\n</script>\n",
    )
    .unwrap();
    std::fs::write(
        cwd.join("Sidebar.svelte"),
        "<script>\n\tfunction formatRelativeTime(iso: string): string {\n\t\tif (!iso) return '';\n\t\tconst sec = Math.floor((Date.now() - new Date(iso).getTime()) / 1000);\n\t\tif (sec < 60) return t.justNow;\n\t\treturn t.daysAgo(1);\n\t}\n</script>\n<div class=\"empty-state\">\n\t<p>{searchQuery ? t.noMatches : t.noSessions}</p>\n</div>\n",
    )
    .unwrap();

    // Langkah 0: 4 `edit_file` paralel persis pola T32 (3 salah simbol karena ingatan stale, 1 bergeser indentasi)
    // Langkah 1: model menerima baris segar terdekat untuk yang gagal & memperbaiki 1 langkah -> selesai!
    let prov = Arc::new(ScriptedProvider::new(vec![
        AssistantReply {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "t32_1".into(),
                    name: "edit_file".into(),
                    args: json!({
                        "path": "ApprovalDialog.svelte",
                        "old": "\tonclick={() => onDecide('allow_session')}",
                        "new": "\tonclick={() => onDecide('approve')}"
                    }),
                },
                ToolCall {
                    id: "t32_2".into(),
                    name: "edit_file".into(),
                    args: json!({
                        "path": "ImprovementBanner.svelte",
                        "old": "\tlet showBanner = $derived(!dismissed && status !== null && (!status.selencodeAvailable || !status.hasApiKey));",
                        "new": "\tlet showBanner = $derived(!dismissed && status !== null && !status.available);"
                    }),
                },
                ToolCall {
                    id: "t32_3".into(),
                    name: "edit_file".into(),
                    args: json!({
                        "path": "Sidebar.svelte",
                        "old": "\tif (diffSec < 60) return t.timeJustNow;",
                        "new": "\tif (sec < 60) return t.justNow;"
                    }),
                },
                ToolCall {
                    id: "t32_4".into(),
                    name: "edit_file".into(),
                    args: json!({
                        "path": "Sidebar.svelte",
                        "old": "  <div class=\"empty-state\">\n    <p>{searchQuery ? t.noSessionsFound : t.noSessions}</p>\n  </div>",
                        "new": "  <div class=\"empty-state\">\n    <p>{searchQuery ? t.noSessionsFound : t.noWorkspaceSessions}</p>\n  </div>"
                    }),
                },
            ],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "t32_fix".into(),
                name: "edit_file".into(),
                args: json!({
                    "path": "ApprovalDialog.svelte",
                    "old": "  onclick={() => onDecide('approve_all')}",
                    "new": "  onclick={() => onDecide('approve')}"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
        },
        AssistantReply {
            text: "Seluruh 4 komponen pulih tanpa dibunuh rem stagnasi.".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
        },
    ]));

    let reg = default_registry();
    let mut ctx = Ctx::new(cwd.clone(), true);
    ctx.guard.enabled = true;
    let mut msgs = Vec::new();
    let (reply, _) = run_turn_with_mode(
        prov.clone(),
        &reg,
        &ctx,
        &mut msgs,
        "Perbaiki komponen Web UI",
        0,
        TurnMode::Execute,
        None,
    )
    .await
    .unwrap();

    assert_eq!(prov.idx.load(Ordering::SeqCst), 3, "4 edit_file gagal paralel TIDAK BOLEH memutus giliran!");
    assert!(reply.contains("pulih tanpa dibunuh"), "{reply}");
    let seen = prov.seen_tool_results.lock().unwrap();
    assert!(seen[0].contains("Maksudmu baris") && seen[0].contains("approve_all"), "{}", seen[0]);
    assert!(
        !seen[0].contains("Deteksi Stagnasi") && !seen[0].contains("argumen identik"),
        "batch paralel berbeda tidak boleh memicu alarm palsu: {}",
        seen[0]
    );
    // Edit perbaikan dengan spasi (bukan tab) pada langkah 1 harus sukses via `indent_preserving`!
    assert!(seen[1].contains("cocok via indent_preserving"), "{}", seen[1]);
    assert!(std::fs::read_to_string(cwd.join("ApprovalDialog.svelte")).unwrap().contains("\tonclick={() => onDecide('approve')}"));

    let _ = std::fs::remove_dir_all(&cwd);
}

// =========================================================================
// TES 4 — PORT HERMES `fuzzy_match.py` (10 strategi, gutter `N|`, `already_applied`,
// `find_closest_lines` char-level + visualisasi `→`/`·`, & galat mengajar lintas tool)
// =========================================================================

#[tokio::test]
async fn hermes_fuzzy_strategies_gutter_already_applied_and_teaching_errors() {
    // 1. whitespace_normalized (spasi ganda di dalam baris)
    let (out_ws, s_ws) = fuzzy_find_and_replace(
        "const   total   =  a + b;\n",
        "const total = a + b;",
        "const total = a + b + 1;",
        "calc.ts",
    )
    .unwrap();
    assert_eq!(s_ws, "whitespace_normalized");
    assert_eq!(out_ws, "const total = a + b + 1;\n");

    // 2. escape_normalized (\t literal ter-double-escape)
    let (out_esc, s_esc) = fuzzy_find_and_replace(
        "fn f() {\n\treturn 1;\n}\n",
        "\\treturn 1;",
        "\\treturn 2;",
        "f.rs",
    )
    .unwrap();
    assert_eq!(s_esc, "escape_normalized");
    assert!(out_esc.contains("\treturn 2;"));

    // 3. whitespace_collapsed (teks hard-wrapped lintas baris)
    let (out_wc, s_wc) = fuzzy_find_and_replace(
        "const msg = 'hello'\n  + ' world';\n",
        "const msg = 'hello' + ' world';",
        "const msg = 'hi world';",
        "wrap.ts",
    )
    .unwrap();
    assert_eq!(s_wc, "whitespace_collapsed");
    assert_eq!(out_wc, "const msg = 'hi world';\n");

    // 4. gutter_stripped (model tak sengaja menyalin awalan `42| ` dari read_file)
    let (out_g, s_g) = fuzzy_find_and_replace(
        "fn alpha() {\n    let x = 1;\n    let y = 2;\n}\n",
        "  2|     let x = 1;\n  3|     let y = 2;",
        "  2|     let x = 10;\n  3|     let y = 20;",
        "g.rs",
    )
    .unwrap();
    assert_eq!(s_g, "gutter_stripped");
    assert!(out_g.contains("    let x = 10;\n    let y = 20;"));

    // 5. block_anchor (>= 3 baris, anchor pertama & terakhir cocok, baris tengah sedikit bergeser)
    let (out_ba, s_ba) = fuzzy_find_and_replace(
        "function greet(name: string) {\n    // salam standar produksi\n    const label = `Halo ${name}!`;\n    return label;\n}\n",
        "function greet(name: string) {\n    // salam standar\n    const label = `Halo ${name}!`;\n    return label;\n}",
        "function greet(name: string) {\n    return `Hi ${name}`;\n}",
        "greet.ts",
    )
    .unwrap();
    assert_eq!(s_ba, "block_anchor");
    assert!(out_ba.contains("return `Hi ${name}`;"));

    // 6. already_applied idempotency
    let (_, s_aa) = fuzzy_find_and_replace(
        "export const THEME_VERSION = 'moonlit-v2';\n",
        "export const THEME_VERSION = 'moonlit-v1';",
        "export const THEME_VERSION = 'moonlit-v2';",
        "theme.ts",
    )
    .unwrap();
    assert_eq!(s_aa, "already_applied");

    // 7. find_closest_lines menampilkan visualisasi tab vs spasi (`→` vs `·`)
    let ws_hint = find_closest_lines(
        "    return t.justNow;\n    return t.wrongLine;",
        "\treturn t.justNow;\n\treturn t.daysAgo(1);\n",
        1,
        2,
    )
    .expect("wajib menghasilkan petunjuk baris terdekat");
    assert!(ws_hint.contains("→") && ws_hint.contains("·"), "visualisasi tab/spasi wajib muncul: {ws_hint}");

    // 8. Pesan galat mengajar di `read_file` (berkas saudara saat NotFound + rentang baris sah)
    let cwd = temp_dir("teaching-errs");
    std::fs::write(cwd.join("ChatPanel.svelte"), "baris 1\nbaris 2\n").unwrap();
    let reg = default_registry();
    let ctx = Ctx::new(cwd.clone(), true);

    let enoent = reg
        .get("read_file")
        .unwrap()
        .run(json!({"path": "ChatMessage.svelte"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        enoent.contains("ChatPanel.svelte"),
        "galat NotFound wajib menawarkan berkas saudara terdekat: {enoent}"
    );

    let bad_range = reg
        .get("read_file")
        .unwrap()
        .run(json!({"path": "ChatPanel.svelte", "start": 50}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        bad_range.contains("start=1..=2"),
        "galat start melebihi baris wajib menyebut rentang sah: {bad_range}"
    );

    let bad_regex = reg
        .get("search_text")
        .unwrap()
        .run(json!({"query": "[unclosed"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        bad_regex.contains("fixed_strings: true"),
        "galat regex tidak valid wajib menyarankan fixed_strings: {bad_regex}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

// =========================================================================
// TES 5 — REM BUNTU SUNGGUHAN (6 RONDE PENUH) + PAGU PERJALANAN + REGRESI TOKEN
// =========================================================================

#[test]
fn genuine_deadlock_brake_journey_budgets_and_lean_prompt_regression() {
    // 1. Klasifikasi penolakan gerbang harness
    assert!(is_harness_gate_denial("ERROR: path '/x' ditolak: di luar folder project (/cwd)"));
    assert!(is_harness_gate_denial("ERROR: path '/x' ditolak: arsip spillover/pruned milik sesi lain"));
    assert!(is_harness_gate_denial("ERROR: perintah ditolak demi keamanan"));
    assert!(!is_harness_gate_denial("ERROR: 'old' tidak ditemukan di src/app.ts"));

    // 2. 10 ronde beruntun penolakan gerbang harness TIDAK PERNAH memicu stagnasi!
    let mut lg_gate = LoopGuard::with_default_guards();
    for r in 0..10 {
        lg_gate.begin_round();
        let _ = lg_gate.record_with_result(
            "read_file",
            &json!({"path": format!("/outside/file_{r}.ts")}),
            "ERROR: path '/outside' ditolak: di luar folder project (/cwd)",
            true,
        );
        lg_gate.finish_round();
        assert!(!lg_gate.is_stagnated(), "penolakan gerbang ronde #{r} tidak boleh memicu rem");
    }

    // 3. 5 ronde gagal diselingi 1 sukses -> reset ke 0; baru 6 ronde beruntun nol kemajuan -> stagnated!
    let mut lg_real = LoopGuard::with_default_guards();
    for r in 0..5 {
        lg_real.begin_round();
        let _ = lg_real.record_with_result(
            "edit_file",
            &json!({"path": format!("a{r}.ts"), "old": "x", "new": "y"}),
            "ERROR: 'old' tidak ditemukan",
            true,
        );
        lg_real.finish_round();
        assert!(!lg_real.is_stagnated());
    }
    // 1 sukses menyela -> reset total!
    lg_real.begin_round();
    let _ = lg_real.record_with_result("edit_file", &json!({"path": "ok.ts"}), "OK: ok.ts diedit.", false);
    lg_real.finish_round();
    assert_eq!(lg_real.no_progress_rounds(), 0);
    assert!(!lg_real.is_stagnated());

    // 6 ronde penuh berturut-turut tanpa satu pun keberhasilan -> buntu sungguhan!
    for r in 0..MAX_NO_PROGRESS_ROUNDS {
        lg_real.begin_round();
        let _ = lg_real.record_with_result(
            "run_shell",
            &json!({"command": format!("failing_cmd_{r}")}),
            "ERROR: exit code: 1",
            true,
        );
        lg_real.finish_round();
        if r + 1 < MAX_NO_PROGRESS_ROUNDS {
            assert!(!lg_real.is_stagnated(), "ronde {} belum boleh stagnasi", r + 1);
        } else {
            assert!(lg_real.is_stagnated(), "ronde {MAX_NO_PROGRESS_ROUNDS} wajib deteksi buntu sungguhan");
        }
    }

    // 4. Pagu perjalanan subagent selaras Hermes
    assert_eq!(CHILD_MAX_STEPS, 30);
    assert_eq!(WORKER_MAX_STEPS, 50);

    // 5. Regresi A+B: prompt awal ramping + core tools WAJIB tetap < 2.000 token!
    let cwd = temp_dir("lean-reg");
    let reg = default_registry();
    let active = select_initial_toolsets("Halo, cek isi folder ini", &cwd, true, TurnMode::Execute);
    let specs = active_tool_specs_for_turn(&reg, &active, &std::collections::HashSet::new(), TurnMode::Execute, false);
    let sys = build_system_prompt(&cwd, &specs);
    let msgs = vec![Message::text(Role::System, sys), Message::text(Role::User, "Halo")];
    let bd = analyze_token_breakdown(&msgs, &specs, reg.names().len());
    assert!(
        bd.total_tokens() < 2_000,
        "regresi pagu token awal: {} >= 2000",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}
