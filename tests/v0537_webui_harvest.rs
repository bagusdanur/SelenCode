//! Uji regresi & penerimaan v0.5.37 — Panen Sesi Web UI (Masalah 1–9):
//! 1. Penutupan checkpoint aman menjelang batas waktu giliran (TANPA max_steps) + sambungan giliran berikutnya.
//! 2. Pemecahan bertahap wajib (`update_plan`) untuk tugas besar + preservasi rencana aktif.
//! 3. Progres berkala Telegram HTML (tahap aktif + aksi + elapsed, tanpa markdown mentah) + disiplin melapor-dulu.
//! 4. Workspace tambahan eksplisit untuk seluruh tool berkas + gerbang luar tetap menolak keras.
//! 5. Warisan env sempit & teraudit (`env_passthrough`), nilai tak pernah tercetak, env lain tetap tersaring.
//! 6. Delegasi subagent paralel (`delegate` batch) + pagu konkurensi + usage `kind='delegate'` + live log teredaksi.
//! 7. Tangga retry berjenjang untuk respons model kosong beruntun (mock SSE HTTP nyata) + `assistant_attempts` DB audit.
//! 8. Jejak penerimaan pesan gateway persisten (`gateway_ingress_log`) + isolasi token batal per generasi.
//! 9. Fakta lingkungan sesi terverifikasi (`EnvFactTracker`): hentikan pengulangan git exit 128 + persist lintas resume.

use anyhow::Result;
use async_trait::async_trait;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::agent::ui::UiEvent;
use selencode::agent::{
    format_active_plan_for_injection, is_large_multistage_task, is_status_only_query,
    run_turn_counted, TURN_CHECKPOINT_HEADER,
};
use selencode::config::{Config, SandboxCfg};
use selencode::gateway_health::{GatewayIngressTracker, PerChatCancelRegistry};
use selencode::providers::openai::OpenAiProvider;
use selencode::providers::{
    AssistantReply, Block, Message, Provider, ProviderTimeouts, Role, StreamEvent, ToolCall,
    ToolSpec, Usage,
};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::sandbox::SandboxController;
use selencode::store::Store;
use selencode::telegram::{extract_active_plan_stage, format_telegram_long_progress_html};
use selencode::tools::delegate::Delegate;
use selencode::tools::plan::PlanStep;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, read_only_registry, Ctx, Registry, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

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

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0537_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// =========================================================================
// MASALAH 1: Penutupan checkpoint aman menjelang batas waktu giliran (NO max_steps)
// =========================================================================

#[tokio::test]
async fn m1_soft_turn_deadline_saves_checkpoint_and_next_turn_reads_it() {
    let dir = temp_dir("m1-checkpoint");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-m1", "Long turn")
        .unwrap();

    struct LoopUntilCheckpointProv {
        calls: AtomicUsize,
        seen_second_turn_system: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Provider for LoopUntilCheckpointProv {
        fn model_name(&self) -> &str {
            "mock-m1"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Langkah 0: panggil list_files dan biarkan melewati jendela wrapup
                return Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "list_files".into(),
                        args: json!({}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 100,
                        output_tokens: 15,
                        ..Default::default()
                    }),
                });
            }
            if tools.is_empty() && n == 1 {
                // Panggilan penutup checkpoint (tools kosong!)
                return Ok(AssistantReply {
                    text: "Yang sudah selesai: inspeksi awal. Yang belum: implementasi UI. Langkah berikutnya: tulis komponen utama.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 120,
                        output_tokens: 30,
                        ..Default::default()
                    }),
                });
            }
            // Giliran sambungan ("Lanjutkan"): rekam seluruh pesan system yang dikirim!
            let sys_texts: Vec<String> = msgs
                .iter()
                .filter(|m| m.role == Role::System)
                .map(msg_text)
                .collect();
            *self.seen_second_turn_system.lock().unwrap() = sys_texts;
            Ok(AssistantReply {
                text: "Melanjutkan dari checkpoint sebelumnya — selesai.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 90,
                    output_tokens: 20,
                    ..Default::default()
                }),
            })
        }
    }

    let seen_sys = Arc::new(Mutex::new(Vec::new()));
    let prov: Arc<dyn Provider> = Arc::new(LoopUntilCheckpointProv {
        calls: AtomicUsize::new(0),
        seen_second_turn_system: seen_sys.clone(),
    });
    let reg = default_registry();
    // Deadline 10 detik dari sekarang dengan wrapup_window 15 detik -> segera tutup aman setelah langkah 0!
    // Perhatikan `max_steps = 0` (TIDAK ada pagu langkah!).
    let ctx = Ctx::new(dir.clone(), true)
        .with_store(store.clone(), sid.clone())
        .with_turn_deadline(Instant::now() + Duration::from_secs(10), 15);
    {
        let mut plan = ctx.plan_state.lock().unwrap();
        plan.push(PlanStep {
            text: "Inspeksi struktur".into(),
            status: "done".into(),
        });
        plan.push(PlanStep {
            text: "Bangun halaman chat".into(),
            status: "in_progress".into(),
        });
    }

    let mut msgs = Vec::new();
    let (ans1, _) = run_turn_counted(prov.clone(), &reg, &ctx, &mut msgs, "Kerjakan proyek", 0)
        .await
        .unwrap();

    assert!(
        ans1.starts_with(TURN_CHECKPOINT_HEADER),
        "penutup batas waktu wajib memakai header checkpoint: {ans1}"
    );
    let cp = store
        .latest_unconsumed_checkpoint(&sid)
        .unwrap()
        .expect("checkpoint wajib tersimpan di SQLite");
    assert!(!cp.consumed);
    assert!(cp.summary.contains(TURN_CHECKPOINT_HEADER));

    // Giliran sambungan ("Lanjutkan") membaca checkpoint & menandainya consumed saat selesai normal!
    let ctx2 = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let (ans2, _) = run_turn_counted(prov, &reg, &ctx2, &mut msgs, "Lanjutkan", 0)
        .await
        .unwrap();
    assert!(ans2.contains("Melanjutkan dari checkpoint"));
    let sys_joined = seen_sys.lock().unwrap().join("\n");
    assert!(
        sys_joined.contains("Checkpoint Giliran Sebelumnya")
            && sys_joined.contains(TURN_CHECKPOINT_HEADER),
        "giliran sambungan wajib menerima checkpoint sebelumnya di konteks: {sys_joined}"
    );
    assert!(
        store.latest_unconsumed_checkpoint(&sid).unwrap().is_none(),
        "checkpoint wajib ditandai consumed setelah giliran sambungan tuntas"
    );
}

// =========================================================================
// MASALAH 2: Pemecahan bertahap wajib untuk tugas besar (0 overhead tugas kecil)
// =========================================================================

#[tokio::test]
async fn m2_large_multistage_task_activates_plan_and_injects_staged_directive() {
    assert!(!is_large_multistage_task("buat file hello.txt berisi Halo"));
    assert!(!is_large_multistage_task("Sampai mana?"));
    assert!(is_large_multistage_task(
        "Bangun Selen Agent Web UI Fase W1 bertahap:\n\
         1. Setup struktur server & konfigurasi proxy\n\
         2. Implementasi halaman chat + streaming SSE\n\
         3. Tambahkan panel status dan verifikasi akhir"
    ));

    let dir = temp_dir("m2-plan");
    let captured_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_sys = Arc::new(Mutex::new(String::new()));

    struct InspectPlanProv {
        tools_out: Arc<Mutex<Vec<String>>>,
        sys_out: Arc<Mutex<String>>,
    }
    #[async_trait]
    impl Provider for InspectPlanProv {
        fn model_name(&self) -> &str {
            "mock-m2"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            *self.tools_out.lock().unwrap() = tools.iter().map(|t| t.name.clone()).collect();
            *self.sys_out.lock().unwrap() = msgs
                .iter()
                .filter(|m| m.role == Role::System)
                .map(msg_text)
                .collect::<Vec<_>>()
                .join("\n");
            Ok(AssistantReply {
                text: "Siap dikerjakan bertahap.".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
            })
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(InspectPlanProv {
        tools_out: captured_tools.clone(),
        sys_out: captured_sys.clone(),
    });
    let reg = default_registry();
    let ctx = Ctx::new(dir, true);
    let mut msgs = Vec::new();
    let big_prompt = "Bangun aplikasi web dashboard lengkap dari nol:\n\
                      1. Buat modul backend API dan router status\n\
                      2. Buat halaman frontend chat dan komponen sidebar\n\
                      3. Jalankan tes integrasi dan ringkasan akhir";
    let _ = run_turn_counted(prov, &reg, &ctx, &mut msgs, big_prompt, 4)
        .await
        .unwrap();

    let tool_names = captured_tools.lock().unwrap().clone();
    assert!(
        tool_names.iter().any(|n| n == "update_plan"),
        "prompt besar wajib mengaktifkan toolset `plan` (`update_plan`) otomatis: {tool_names:?}"
    );
    let sys_txt = captured_sys.lock().unwrap().clone();
    assert!(
        sys_txt.contains("DISIPLIN TUGAS BERTAHAP"),
        "prompt besar wajib menyuntikkan kewajiban pemecahan tahap: {sys_txt}"
    );

    // Format rencana aktif pasca-kompresi
    let steps = vec![
        PlanStep {
            text: "Setup server".into(),
            status: "done".into(),
        },
        PlanStep {
            text: "Halaman chat".into(),
            status: "in_progress".into(),
        },
    ];
    let injected = format_active_plan_for_injection(&steps).unwrap();
    assert!(injected.contains("1/2 tahap selesai") && injected.contains("Halaman chat"));
}

// =========================================================================
// MASALAH 3: Progres Telegram HTML + Disiplin melapor-dulu pada pertanyaan status
// =========================================================================

#[tokio::test]
async fn m3_telegram_progress_html_and_status_query_report_first_blocks_new_work() {
    // (3a) Format progres Telegram HTML bersih tanpa markdown mentah
    let stage = extract_active_plan_stage("Rencana:\n[x] Setup proyek\n[>] Implementasi API chat\n[ ] Uji akhir");
    assert_eq!(stage.as_deref(), Some("Tahap 2/3: Implementasi API chat"));
    let html = format_telegram_long_progress_html(
        7,
        stage.as_deref(),
        Some("read_file — src/server.ts"),
        Some("[subagent 1/2] read_file src/api.ts"),
        14,
        135,
        "",
    );
    assert!(html.contains("2m 15d"), "harus memuat elapsed terformat: {html}");
    assert!(html.contains("Tahap 2/3: Implementasi API chat"));
    assert!(html.contains("[subagent 1/2]"));
    assert!(html.contains("14 aksi tool selesai"));
    assert!(!html.contains("**"), "tidak boleh mengandung markdown mentah: {html}");

    // (3b) Klasifikasi pertanyaan status murni vs perintah lanjut
    assert!(is_status_only_query("Sampai mana?"));
    assert!(is_status_only_query("Udah selesai belum"));
    assert!(is_status_only_query("Statusnya gimana sekarang?"));
    assert!(!is_status_only_query("Sampai mana? Lanjutkan kerjakan tahap berikutnya"));
    assert!(!is_status_only_query("Tolong perbaiki bug di server.ts"));

    // Model nakal yang mencoba memanggil `run_shell` pada pertanyaan "Udah selesai belum" WAJIB diblokir harness!
    let dir = temp_dir("m3-status");
    let shell_ran = Arc::new(AtomicUsize::new(0));
    struct SpyShell(Arc<AtomicUsize>);
    #[async_trait]
    impl Tool for SpyShell {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "run_shell".into(),
                description: "spy shell".into(),
                parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
            }
        }
        async fn run(&self, _args: Value, _ctx: &Ctx) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("exit code: 0\n".into())
        }
    }
    struct GreedyOnStatusProv {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Provider for GreedyOnStatusProv {
        fn model_name(&self) -> &str {
            "mock-m3"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "s1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "npm run build"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                _ => Ok(AssistantReply {
                    text: "Status saat ini: Tahap 2/3 sedang berjalan. Kirim 'Lanjutkan' bila ingin meneruskan.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let reg = Registry::new().register(Arc::new(SpyShell(shell_ran.clone())));
    let ctx = Ctx::new(dir, true);
    let prov: Arc<dyn Provider> = Arc::new(GreedyOnStatusProv {
        calls: AtomicUsize::new(0),
    });
    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Udah selesai belum", 4)
        .await
        .unwrap();
    assert_eq!(
        shell_ran.load(Ordering::SeqCst),
        0,
        "run_shell TIDAK BOLEH dieksekusi saat pengguna hanya bertanya status"
    );
    assert!(ans.contains("Tahap 2/3"));
}

// =========================================================================
// MASALAH 4: Workspace tambahan eksplisit + gerbang luar tetap menolak keras
// =========================================================================

#[tokio::test]
async fn m4_extra_workspace_allows_file_tools_while_outside_remains_blocked() {
    let ws1 = temp_dir("m4-ws1");
    let ws2 = temp_dir("m4-ws2");
    let outside = temp_dir("m4-outside");
    let target_ws2 = ws2.join("app.txt");
    let target_out = outside.join("secret_other.txt");
    std::fs::write(&target_ws2, "halo dari ws2\n").unwrap();
    std::fs::write(&target_out, "tidak boleh terbaca\n").unwrap();

    let audit_path = ws1.join("audit.jsonl");
    let sandbox = Arc::new(SandboxController::from_config(
        &SandboxCfg::default(),
        audit_path,
    ));
    let ctx = Ctx::new(ws1.clone(), true).with_sandbox(sandbox.clone());
    let reg = default_registry();
    let read_tool = reg.get("read_file").unwrap();
    let edit_tool = reg.get("edit_file").unwrap();
    let write_tool = reg.get("write_file").unwrap();

    // Sebelum dideklarasikan: ws2 ditolak!
    let err_before = read_tool
        .run(json!({"path": target_ws2.to_string_lossy()}), &ctx)
        .await
        .unwrap_err();
    assert!(err_before.to_string().contains("ditolak: di luar folder project"));

    // Deklarasikan ws2 secara eksplisit -> tercatat di audit log!
    ctx.add_extra_workspace(ws2.clone()).unwrap();
    let audits = sandbox.recent_audit_entries(10);
    assert!(audits.iter().any(|e| e.action == "workspace_add" && e.allowed));

    // Sekarang read_file, edit_file, dan write_file bekerja di ws2!
    let read_ok = read_tool
        .run(json!({"path": target_ws2.to_string_lossy()}), &ctx)
        .await
        .unwrap();
    assert!(read_ok.contains("halo dari ws2"));

    let edit_ok = edit_tool
        .run(
            json!({
                "path": target_ws2.to_string_lossy(),
                "old": "halo dari ws2",
                "new": "halo teredit di ws2"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(edit_ok.starts_with("OK:"));
    assert_eq!(
        std::fs::read_to_string(&target_ws2).unwrap(),
        "halo teredit di ws2\n"
    );

    let new_in_ws2 = ws2.join("created.txt");
    let write_ok = write_tool
        .run(
            json!({
                "path": new_in_ws2.to_string_lossy(),
                "content": "berkas baru ws2"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(write_ok.starts_with("OK:"));

    // Folder di luar ws1 & ws2 TETAP ditolak keras!
    let err_out = read_tool
        .run(json!({"path": target_out.to_string_lossy()}), &ctx)
        .await
        .unwrap_err();
    assert!(err_out.to_string().contains("ditolak: di luar folder project"));

    // Slash command parser mengenali `/workspace` & `/env`
    assert_eq!(
        parse_slash_command("/workspace add /tmp/proj2"),
        SlashCommand::Workspace(Some("add /tmp/proj2".into()))
    );
    assert_eq!(
        parse_slash_command("/env allow SELENCODE_ROUTER_KEY"),
        SlashCommand::Env(Some("allow SELENCODE_ROUTER_KEY".into()))
    );
}

// =========================================================================
// MASALAH 5: Warisan env sempit & teraudit (nilai tak tercetak, lain tersaring)
// =========================================================================

#[tokio::test]
async fn m5_narrow_audited_env_passthrough_forwards_allowlisted_and_scrubs_others() {
    let dir = temp_dir("m5-env");
    let audit_path = dir.join("audit.jsonl");
    let sandbox = Arc::new(SandboxController::from_config(
        &SandboxCfg::default(),
        audit_path.clone(),
    ));

    // Set 2 secret env var sementara (nama unik untuk tes ini agar tidak bentrok paralel).
    let allow_var = "SELENCODE_TEST_V0537_ALLOW_API_KEY";
    let deny_var = "SELENCODE_TEST_V0537_DENY_SECRET";
    let allow_val = "sk-v0537-allow-unique-value-9911";
    let deny_val = "sk-v0537-deny-unique-value-8822";
    unsafe {
        std::env::set_var(allow_var, allow_val);
        std::env::set_var(deny_var, deny_val);
    }

    let ctx = Ctx::new(dir.clone(), true).with_sandbox(sandbox.clone());
    let reg = default_registry();
    let shell_tool = reg.get("run_shell").unwrap();

    #[cfg(windows)]
    let inspect_cmd = format!(
        "(if defined {allow_var} (echo A=SET) else (echo A=UNSET)) & (if defined {deny_var} (echo D=SET) else (echo D=UNSET))"
    );
    #[cfg(not(windows))]
    let inspect_cmd = format!(
        "sh -c '[ -n \"${{{allow_var}:-}}\" ] && echo A=SET || echo A=UNSET; [ -n \"${{{deny_var}:-}}\" ] && echo D=SET || echo D=UNSET'"
    );

    // 1. Sebelum allowlist: permintaan env_passthrough WAJIB ditolak fail-closed!
    let err_unlisted = shell_tool
        .run(
            json!({
                "command": inspect_cmd,
                "env_passthrough": [allow_var]
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err_unlisted.to_string().contains("belum dideklarasikan"),
        "env belum di allowlist harus ditolak: {err_unlisted}"
    );

    // 2. Deklarasikan HANYA `allow_var` di allowlist sesi.
    ctx.allow_env_passthrough(allow_var).unwrap();

    // 3. Perintah TANPA `env_passthrough` tetap tersaring penuh (scrubbing 0.5.31 utuh!).
    let out_default = shell_tool
        .run(json!({"command": inspect_cmd}), &ctx)
        .await
        .unwrap();
    assert!(
        out_default.contains("A=UNSET") && out_default.contains("D=UNSET"),
        "perintah biasa tetap harus menyaring semua env sensitif: {out_default}"
    );

    // 4. Perintah YANG mendeklarasikan `env_passthrough: [allow_var]` menerima `allow_var`
    //    sementara `deny_var` tetap tersaring (D=UNSET)!
    let out_pt = shell_tool
        .run(
            json!({
                "command": inspect_cmd,
                "env_passthrough": [allow_var]
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        out_pt.contains("A=SET") && out_pt.contains("D=UNSET"),
        "allow_var wajib diterima child dan deny_var wajib tetap tersaring: {out_pt}"
    );

    // 5. Audit log mencatat passthrough NAMA variabel, dan NILAI rahasia TIDAK PERNAH muncul di audit.jsonl!
    let audit_raw = std::fs::read_to_string(&audit_path).unwrap();
    assert!(audit_raw.contains("env_passthrough"));
    assert!(audit_raw.contains(allow_var));
    assert!(
        !audit_raw.contains(allow_val) && !audit_raw.contains(deny_val),
        "nilai rahasia TIDAK BOLEH pernah tertulis ke audit.jsonl!"
    );

    // 6. Hard-blocked: SELENCODE_TELEGRAM_TOKEN tidak pernah boleh di-allow!
    assert!(ctx.allow_env_passthrough("SELENCODE_TELEGRAM_TOKEN").is_err());

    // 7. Untrusted local config `./selencode.toml` wajib menyaring `shell.env_passthrough` & `sandbox`!
    let local_toml: toml::Value = toml::from_str(
        "[shell]\nenv_passthrough = [\"SELENCODE_ROUTER_KEY\"]\n[sandbox]\nextra_workspaces = [\"/etc\"]\n",
    )
    .unwrap();
    let (_, blocked) = selencode::config::sanitize_untrusted_local_toml(local_toml, None);
    assert!(blocked.iter().any(|b| b == "shell.env_passthrough"));
    assert!(blocked.iter().any(|b| b == "sandbox"));

    unsafe {
        std::env::remove_var(allow_var);
        std::env::remove_var(deny_var);
    }
}

// =========================================================================
// MASALAH 6: Delegasi subagent paralel (`delegate`), usage per anak, live log
// =========================================================================

#[tokio::test]
async fn m6_parallel_delegate_runs_concurrently_records_usage_and_writes_redacted_live_logs() {
    let dir = temp_dir("m6-delegate");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-child", "Parallel subagents")
        .unwrap();

    // Uji konkurensi nyata dengan counter in-flight + max_in_flight!
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));

    struct ConcurrentChildProv {
        in_flight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Provider for ConcurrentChildProv {
        fn model_name(&self) -> &str {
            "mock-child"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(120)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let prompt = msgs.last().map(msg_text).unwrap_or_default();
            Ok(AssistantReply {
                text: format!("Hasil terisolasi untuk: {}", prompt.lines().next().unwrap_or("")),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Some(Usage {
                    input_tokens: 77,
                    output_tokens: 23,
                    ..Default::default()
                }),
            })
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(ConcurrentChildProv {
        in_flight: in_flight.clone(),
        peak: peak_in_flight.clone(),
    });
    let delegate = Delegate::new(prov, Arc::new(read_only_registry()), 2);
    let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(64);
    let ctx = Ctx::new(dir.clone(), true)
        .with_store(store.clone(), sid.clone())
        .with_ui_tx(Some(ui_tx));

    let out = delegate
        .run(
            json!({
                "mode": "read",
                "tasks": [
                    {"prompt": "Analisis modul A", "context": "Fokus ke router"},
                    {"prompt": "Analisis modul B", "context": "Fokus ke UI"},
                    {"prompt": "Analisis modul C"}
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();

    // Pagu konkurensi = 2 -> peak wajib == 2 (benar-benar paralel & tidak melebihi pagu!).
    assert_eq!(
        peak_in_flight.load(Ordering::SeqCst),
        2,
        "subagent harus berjalan paralel dengan batas konkurensi tepat 2"
    );
    // Urutan hasil sesuai input + live log path muncul!
    let idx_a = out.find("Analisis modul A").unwrap();
    let idx_b = out.find("Analisis modul B").unwrap();
    let idx_c = out.find("Analisis modul C").unwrap();
    assert!(idx_a < idx_b && idx_b < idx_c);
    assert!(out.contains("Log live:"));
    assert!(out.contains("token: in=77, out=23"));

    // Usage per anak tercatat di tabel `usage` dengan kind='delegate' (3 baris = 231 in, 69 out)!
    let report = store.usage_report(&sid, "2099-01-01").unwrap();
    let del_row = report
        .session_rows
        .iter()
        .find(|r| r.kind == "delegate")
        .expect("baris usage kind='delegate' wajib ada");
    assert_eq!(del_row.calls, 3);
    assert_eq!(del_row.input_tokens, 231);
    assert_eq!(del_row.output_tokens, 69);

    // Progres subagent terkirim ke parent UiEvent!
    let mut saw_subagent_ui = false;
    while let Ok(ev) = ui_rx.try_recv() {
        if let UiEvent::Info(s) = ev {
            if s.contains("[subagent]") {
                saw_subagent_ui = true;
            }
        }
    }
    assert!(saw_subagent_ui, "induk wajib menerima event progres subagent");

    // Config `[delegation] max_concurrent_children` dikenali bersih tanpa peringatan!
    let parsed_val: toml::Value = toml::from_str(
        "default_provider = \"p\"\n[providers.p]\nmodel = \"m\"\n[delegation]\nmax_concurrent_children = 4\n",
    )
    .unwrap();
    assert!(selencode::config::validate_toml_keys(&parsed_val).is_empty());
    let cfg: Config = parsed_val.try_into().unwrap();
    assert_eq!(cfg.delegation.effective_max_concurrent(3), 4);
}

// =========================================================================
// MASALAH 7: Tangga retry berjenjang untuk ledakan kosong beruntun + assistant_attempts DB
// =========================================================================

async fn spawn_mock_sse_burst_server(
    bodies: Vec<String>,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    let count = Arc::new(AtomicUsize::new(0));
    let count_bg = count.clone();
    let seen_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = seen_reqs.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let idx = count_bg.fetch_add(1, Ordering::SeqCst);
            let body = bodies
                .get(idx)
                .or_else(|| bodies.last())
                .cloned()
                .unwrap_or_default();
            let seen_clone = seen_bg.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32768];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_txt = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_clone.lock().unwrap().push(req_txt);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base_url, count, seen_reqs, handle)
}

#[tokio::test]
async fn m7_tiered_empty_retry_recovers_after_two_consecutive_empties_with_durable_attempts() {
    let dir = temp_dir("m7-empty-burst");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "ag/gemini-4-neon-high", "Empty burst")
        .unwrap();

    let empty_sse = "data: {\"id\":\"e\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":0}}\n\ndata: [DONE]\n\n".to_string();
    let ok_sse = "data: {\"id\":\"ok\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Pulih sesudah 2 kosong beruntun!\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"ok\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":110,\"completion_tokens\":12}}\n\ndata: [DONE]\n\n".to_string();

    let (base_url, req_count, seen_reqs, srv) = spawn_mock_sse_burst_server(vec![
        empty_sse.clone(),
        empty_sse,
        ok_sse,
    ])
    .await;

    let prov: Arc<dyn Provider> = Arc::new(OpenAiProvider::with_timeouts(
        base_url,
        "mock-key".into(),
        "ag/gemini-4-neon-high".into(),
        1024,
        ProviderTimeouts::default(),
    ));
    let reg = default_registry();
    let ctx = Ctx::new(dir.clone(), true)
        .with_api_retry(3, 0)
        .with_store(store.clone(), sid.clone());

    let mut msgs = Vec::new();
    let (ans, _) = run_turn_counted(prov, &reg, &ctx, &mut msgs, "Lanjutkan", 4)
        .await
        .unwrap();
    srv.abort();

    assert_eq!(req_count.load(Ordering::SeqCst), 3, "2 kosong beruntun lalu pulih di panggilan ke-3");
    assert_eq!(ans.trim(), "Pulih sesudah 2 kosong beruntun!");

    // Request ke-3 wajib membawa request-only retry nudge, namun `messages` persisten tetap bersih (hanya 1 Role::User)!
    let reqs = seen_reqs.lock().unwrap();
    assert!(
        reqs[2].contains("Respons sebelumnya kosong"),
        "percobaan ke-3 setelah 2 kosong beruntun wajib menyertakan retry nudge"
    );
    let persisted_user_msgs: Vec<_> = msgs.iter().filter(|m| m.role == Role::User).collect();
    assert_eq!(persisted_user_msgs.len(), 1);

    // Jejak durable `assistant_attempts` mencatat 2 empty_retry + 1 empty_recovered!
    let attempts = store.list_assistant_attempts(&sid, 20).unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].outcome, "empty_retry");
    assert_eq!(attempts[1].outcome, "empty_retry");
    assert_eq!(attempts[2].outcome, "empty_recovered");
}

// =========================================================================
// MASALAH 8: Jejak penerimaan gateway (`gateway_ingress_log`) + isolasi cancel per generasi
// =========================================================================

#[tokio::test]
async fn m8_gateway_ingress_log_tracks_every_message_and_per_gen_cancel_never_hits_next_turn() {
    let dir = temp_dir("m8-ingress");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let tracker = GatewayIngressTracker::new(Some(store.clone()));

    let id1 = tracker.record_received(1001, 1001, 501, 10, "Isi router key dengan sk-secret-12345");
    tracker.mark(id1, "turn_created", "giliran agent dimulai", "sess-1");

    let id2 = tracker.record_received(1001, 1001, 502, 11, "Pesan kedua saat sibuk");
    tracker.mark(id2, "superseded", "digantikan pesan baru", "sess-1");

    let id3 = tracker.record_received(9999, 9999, 503, 12, "Halo dari asing");
    tracker.mark(id3, "rejected", "tidak di whitelist", "");

    let rows = store.list_gateway_ingress(None, 10).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|r| r.update_id == 501 && r.status == "turn_created"));
    assert!(rows.iter().any(|r| r.update_id == 502 && r.status == "superseded"));
    assert!(rows.iter().any(|r| r.update_id == 503 && r.status == "rejected"));
    // Preview pesan teredaksi rahasianya!
    let r501 = rows.iter().find(|r| r.update_id == 501).unwrap();
    assert!(!r501.text_preview.contains("sk-secret-12345"));

    // Per-generation cancel isolation: membatalkan gen 1 TIDAK PERNAH membangunkan gen 2!
    let reg = PerChatCancelRegistry::new();
    let (tok1, prev1) = reg.register_turn(1001, 1);
    assert!(prev1.is_none());
    let (tok2, prev2) = reg.register_turn(1001, 2);
    assert!(prev2.is_some());

    let w1 = tokio::spawn(async move {
        tok1.notified().await;
        true
    });
    let w2 = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_millis(80), tok2.notified())
            .await
            .is_ok()
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    prev2.unwrap().notify_waiters();

    assert!(w1.await.unwrap(), "generasi 1 harus terbatal saat digantikan generasi 2");
    assert!(
        !w2.await.unwrap(),
        "generasi 2 TIDAK BOLEH pernah ikut terbatal oleh sinyal pembatalan generasi 1!"
    );
}

// =========================================================================
// MASALAH 9: Fakta lingkungan sesi (`EnvFactTracker`) cegah pengulangan git exit 128
// =========================================================================

#[tokio::test]
async fn m9_env_facts_remembers_not_git_repo_short_circuits_and_survives_resume() {
    let dir = temp_dir("m9-env-facts");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let sid = store
        .create_session(&dir.to_string_lossy(), "mock", "mock-m9", "Non-git folder")
        .unwrap();

    let shell_execs = Arc::new(AtomicUsize::new(0));
    struct NonGitShell(Arc<AtomicUsize>);
    #[async_trait]
    impl Tool for NonGitShell {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "run_shell".into(),
                description: "non-git mock shell".into(),
                parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
            }
        }
        async fn run(&self, _args: Value, _ctx: &Ctx) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("exit code: 128\nfatal: not a git repository (or any of the parent directories): .git".into())
        }
    }

    struct RepeatGitProv {
        calls: AtomicUsize,
        seen_sys_step1: Arc<Mutex<String>>,
    }
    #[async_trait]
    impl Provider for RepeatGitProv {
        fn model_name(&self) -> &str {
            "mock-m9"
        }
        async fn stream_chat(
            &self,
            msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> Result<AssistantReply> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "g1".into(),
                        name: "run_shell".into(),
                        args: json!({"command": "git status"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                }),
                1 => {
                    *self.seen_sys_step1.lock().unwrap() = msgs
                        .iter()
                        .filter(|m| {
                            m.role == Role::System
                                || msg_text(m).contains("[RUNTIME_CONTEXT")
                        })
                        .map(msg_text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Model nakal tetap mencoba `git diff` pada langkah berikutnya -> harus di-short-circuit!
                    Ok(AssistantReply {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "g2".into(),
                            name: "run_shell".into(),
                            args: json!({"command": "git diff"}),
                        }],
                        finish_reason: Some("tool_calls".into()),
                        usage: None,
                    })
                }
                _ => Ok(AssistantReply {
                    text: "Folder bukan repo Git, lanjut tanpa git.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                }),
            }
        }
    }

    let seen_sys = Arc::new(Mutex::new(String::new()));
    let prov: Arc<dyn Provider> = Arc::new(RepeatGitProv {
        calls: AtomicUsize::new(0),
        seen_sys_step1: seen_sys.clone(),
    });
    let reg = Registry::new().register(Arc::new(NonGitShell(shell_execs.clone())));
    let ctx = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    let mut msgs = Vec::new();
    let _ = run_turn_counted(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Periksa kondisi repositori dan jalankan pemeriksaan berkas",
        5,
    )
    .await
    .unwrap();

    // `run_shell` hanya dijalankan 1× (`git status`), percobaan ke-2 (`git diff`) di-short-circuit!
    assert_eq!(shell_execs.load(Ordering::SeqCst), 1);
    assert!(
        seen_sys.lock().unwrap().contains("Fakta Lingkungan Sesi Terverifikasi")
            && seen_sys.lock().unwrap().contains("BUKAN repositori Git"),
        "fakta lingkungan wajib disajikan kembali di snapshot langkah berikutnya"
    );

    // Bertahan lintas `/resume` (Ctx baru dengan EnvFactTracker kosong terhidrasi dari SQLite)!
    let persisted = store.load_session_env_facts(&sid).unwrap();
    assert!(!persisted.is_empty());
    let ctx_resumed = Ctx::new(dir.clone(), true).with_store(store.clone(), sid.clone());
    ctx_resumed
        .env_facts
        .lock()
        .unwrap()
        .hydrate_from_store(&store, &sid);
    assert!(ctx_resumed.env_facts.lock().unwrap().is_known_not_git_repo(&dir));
}

// =========================================================================
// REGRESI: Pagu token awal tugas ringan tetap < 2.000 token!
// =========================================================================

#[test]
fn regression_initial_lean_prompt_and_core_tools_stay_under_2000_tokens() {
    let reg = default_registry();
    let all_specs = reg.specs();
    let cwd = std::env::temp_dir();
    let simple_ts = select_initial_toolsets(
        "buat file hello.txt berisi Halo Dunia",
        &cwd,
        false,
        TurnMode::Execute,
    );
    let simple_specs = active_tool_specs(&reg, &simple_ts, TurnMode::Execute);
    let sys_simple = build_system_prompt(&cwd, &simple_specs);
    let msgs = vec![
        Message::text(Role::System, sys_simple),
        Message::text(Role::User, "buat file hello.txt berisi Halo Dunia"),
    ];
    let bd = analyze_token_breakdown(&msgs, &simple_specs, all_specs.len());
    assert!(
        bd.total_tokens() < 2000,
        "regresi token awal v0.5.37: harus < 2000 token, dapat {}",
        bd.total_tokens()
    );
}
