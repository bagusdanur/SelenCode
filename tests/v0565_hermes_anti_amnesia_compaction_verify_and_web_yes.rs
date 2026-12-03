//! Uji regresi & penerimaan v0.5.65 — Adaptasi Hermes Anti-Amnesia Compaction + VerificationTracker
//! Ephemeral Script Guard + `selen web --yes` / `autoApprove`:
//! 1. `compact_messages_structured` WAJIB selalu mempertahankan pesan `Role::User` terakhir (prompt
//!    giliran aktif, mis. "Redesign KasKu jadi gaya Claymorphism") secara verbatim meski giliran
//!    berjalan sudah > 20 pesan (`KEEP_TAIL`), dan `reanchor_current_turn_user_idx` langsung menemukannya.
//! 2. `format_structured_summary_deterministic` menyimpan 4 goal TERBARU (bukan 4 terlama) dan
//!    tidak memasukkan pesan sintetis `[RINGKASAN KONTEKS]` ke daftar goal.
//! 3. `VerificationTracker` mengabaikan skrip inspeksi sementara (`_check-css.mjs`, `_verify*.js`,
//!    `_tmp*`) agar verifikasi `npm run build` yang sudah LULUS tidak dicap salah `BELUM TERVERIFIKASI (BASI)`.
//! 4. `POST /api/chat/stream` menerima `"autoApprove": true` (selain `"approvalMode": "auto"`)
//!    dan meneruskannya sebagai `WebChatRequest::auto_approve == true`, serta prompt awal tetap `< 2.000` token.

use async_trait::async_trait;
use selencode::agent::context::{
    analyze_token_breakdown, build_system_prompt, compact_messages_structured,
    format_structured_summary_deterministic, reanchor_current_turn_user_idx,
};
use selencode::agent::corrector::{is_ephemeral_inspection_script, VerificationTracker};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Block, Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::default_registry;
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::json;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0565_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn v0565_hermes_compaction_preserves_active_user_prompt_verbatim_and_keeps_latest_goals() {
    // Reproduksi eksak insiden live KasKu Claymorphism:
    // - Sesi sudah punya head + ringkasan lama + beberapa giliran lama ("Bagain dark light mode...")
    // - Giliran aktif dimulai dengan prompt baru: "Redesign tampilan aplikasi KasKu jadi gaya Claymorphism"
    // - Giliran aktif sudah menjalankan 13 ronde tool (26 pesan Assistant+Tool > KEEP_TAIL=20)
    // - Saat `compact_messages_structured` menyala, prompt Claymorphism TIDAK BOLEH HILANG!
    let mut msgs = vec![
        Message::text(Role::System, "Kamu adalah Selena."),
        Message::text(Role::User, "Haloo"),
        Message::text(Role::Assistant, "Halo! Ada yang bisa dibantu?"),
        Message::text(Role::User, "Lanjutkan"),
        Message::text(Role::Assistant, "Siap lanjut."),
        Message::text(Role::User, "Udah berfungsi deh"),
        Message::text(Role::Assistant, "Mantap."),
        Message::text(Role::User, "Bagain dark light mode kenapa gak fungsi"),
        Message::text(Role::Assistant, "Sudah diperbaiki dark/light mode-nya."),
        Message::text(Role::User, "Ada bug modal pengeluaran pemasukan"),
        Message::text(Role::Assistant, "Sudah diperbaiki modal-nya."),
        Message::text(Role::User, "Jalankan dan kasih IP nya mana"),
        Message::text(Role::Assistant, "Dev server jalan di 5173."),
    ];

    let clay_prompt = "Redesign tampilan aplikasi KasKu di folder catatan-keuangan jadi gaya Claymorphism yang empuk dan taktil.";
    msgs.push(Message::text(Role::User, clay_prompt));

    // 13 ronde tool aktif (= 26 pesan setelah prompt aktif > KEEP_TAIL 20!)
    for i in 1..=13 {
        let tid = format!("t_{i}");
        msgs.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: tid.clone(),
                name: "read_file".into(),
                args: json!({"path": format!("catatan-keuangan/src/file_{i}.css")}),
            }],
        });
        msgs.push(Message {
            role: Role::Tool,
            content: vec![Block::ToolResult {
                id: tid,
                content: format!("/* chunk {i} */"),
                is_error: false,
            }],
        });
    }

    let compacted = compact_messages_structured(&msgs);
    assert!(
        compacted.len() < msgs.len(),
        "compaction wajib menyusutkan riwayat panjang"
    );

    // 1. Prompt aktif Claymorphism WAJIB masih hadir verbatim di `compacted`!
    let clay_idx = compacted
        .iter()
        .position(|m| m.role == Role::User && m.plain_text() == clay_prompt)
        .expect("prompt aktif giliran berjalan (Claymorphism) HARAM terhapus saat compaction!");

    // 2. `reanchor_current_turn_user_idx` WAJIB menunjuk tepat ke prompt Claymorphism!
    assert_eq!(
        reanchor_current_turn_user_idx(&compacted),
        Some(clay_idx),
        "reanchor_current_turn_user_idx wajib menemukan prompt aktif Claymorphism"
    );

    // 3. `format_structured_summary_deterministic` wajib menyimpan 4 goal TERBARU (bukan 4 terlama)!
    let many_evicted = vec![
        Message::text(Role::User, "Goal 1 lama"),
        Message::text(Role::User, "Goal 2 lama"),
        Message::text(Role::User, "Goal 3 lama"),
        Message::text(Role::User, "Goal 4 tengah"),
        Message::text(Role::User, "Goal 5 baru"),
        Message::text(Role::User, "Goal 6 terbaru"),
    ];
    let summary = format_structured_summary_deterministic(None, &many_evicted);
    assert!(
        summary.contains("Goal 6 terbaru") && summary.contains("Goal 5 baru"),
        "ringkasan wajib menyimpan goal terbaru: {summary}"
    );
    assert!(
        !summary.contains("Goal 1 lama"),
        "goal paling tua harus tergeser saat melebihi 4 goal: {summary}"
    );
}

#[test]
fn v0565_verification_tracker_ignores_ephemeral_inspection_scripts_after_green_build() {
    assert!(is_ephemeral_inspection_script("catatan-keuangan/_check-css.mjs"));
    assert!(is_ephemeral_inspection_script("_verify_output.js"));
    assert!(is_ephemeral_inspection_script("tmp_inspect.py"));
    assert!(!is_ephemeral_inspection_script("catatan-keuangan/src/app.css"));
    assert!(!is_ephemeral_inspection_script("src/routes/+page.svelte"));

    let mut vt = VerificationTracker::new(None);
    // 1. Edit kode sumber produksi
    vt.observe_tool_at_step(
        "edit_file",
        &json!({"path": "catatan-keuangan/src/lib/format.js"}),
        "OK: edited",
        false,
        1,
    );
    assert!(vt.edited_code_file);
    assert!(!vt.verified_after_last_edit);

    // 2. Jalankan `npm run build` -> LULUS (exit code: 0)
    vt.observe_tool_at_step(
        "run_shell",
        &json!({"command": "cd catatan-keuangan && npm run build"}),
        "exit code: 0\n✓ built in 3.62s\n",
        false,
        2,
    );
    assert!(vt.verified_after_last_edit);
    assert_eq!(vt.last_verify_passed, Some(true));

    // 3. Agen membuat skrip inspeksi sementara `_check-css.mjs` setelah build -> TIDAK BOLEH
    //    membatalkan status `verified_after_last_edit == true`!
    vt.observe_tool_at_step(
        "write_file",
        &json!({"path": "catatan-keuangan/_check-css.mjs"}),
        "OK: written",
        false,
        3,
    );
    assert!(
        vt.verified_after_last_edit,
        "menulis skrip inspeksi sementara `_check-css.mjs` tidak boleh membatalkan status build LULUS!"
    );
    assert_eq!(vt.edits_since_last_green_verify, 0);
}

#[tokio::test]
async fn v0565_web_chat_stream_accepts_auto_approve_boolean_and_lean_prompt_under_2000() {
    struct CaptureAutoApproveExecutor {
        seen_auto: Arc<Mutex<Option<bool>>>,
    }
    #[async_trait]
    impl WebChatExecutor for CaptureAutoApproveExecutor {
        async fn run_chat(
            &self,
            req: WebChatRequest,
            events: mpsc::Sender<WebStreamEvent>,
            _approvals: mpsc::Sender<ApprovalRequest>,
        ) {
            *self.seen_auto.lock().unwrap() = Some(req.auto_approve);
            let sid = req.session_id.unwrap_or_else(|| "sess-v0565".into());
            let _ = events
                .send(WebStreamEvent::Start {
                    run_id: req.run_id,
                    session_id: sid.clone(),
                })
                .await;
            let _ = events
                .send(WebStreamEvent::Done {
                    session_id: sid,
                    final_text: "ok".into(),
                })
                .await;
        }
    }

    let dir = temp_dir("web_auto_approve");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let seen = Arc::new(Mutex::new(None));
    let cfg = WebServerConfig {
        bind_addr: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        default_workspace: dir.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "mock-v0565".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "mock-v0565".into(),
            label: "mock-v0565".into(),
        }],
    };
    let handle = start_web_server(
        cfg,
        store,
        Arc::new(CaptureAutoApproveExecutor {
            seen_auto: seen.clone(),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "Halo",
            "cwd": dir.to_string_lossy(),
            "autoApprove": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        Some(true),
        "POST /api/chat/stream wajib menghormati `autoApprove: true`!"
    );
    handle.shutdown();

    // Pagar prompt awal < 2.000 token tetap terjaga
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
        "prompt awal wajib tetap < 2.000 token: {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
