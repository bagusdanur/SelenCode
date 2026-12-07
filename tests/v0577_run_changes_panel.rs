//! Tes integrasi v0.5.77 — Panel Perubahan Berkas (ringkas, Moonlit, tidak memenuhi layar):
//! 1. Snapshot bayangan pra-run menangkap berkas baru, diubah, dihapus (termasuk lewat shell/FS),
//!    dan biner; menghitung `+N -M` akurat & unified diff; pemulihan mengembalikan folder
//!    byte-identik (termasuk menghidupkan berkas terhapus & menghapus direktori kosong baru).
//! 2. Kebijakan retensi SQLite (`MAX_RUN_CHANGES_PER_SESSION = 40`, batas blob 2 MB) menjaga
//!    penyimpanan tidak tumbuh tanpa batas.
//! 3. Web API (`/api/runs/:id/changes`, `/api/runs/:id/diff?path=...`, `/api/runs/:id/restore`,
//!    `/api/sessions/:id/changes`, SSE `done.runChanges`) + aset Moonlit tertanam di `webui-spa.bin`
//!    (`/_app/selen-changes.css` dengan `max-height: min(68dvh` & `width: min(420px`, `/_app/selen-changes.js`).
//! 4. Ringkasan Terminal CLI (batas 10 berkas + `…dan N berkas lain` + `/diff`), Telegram teks polos
//!    (tanpa lampiran diff), dan parser slash command `/diff [berkas]`.

use async_trait::async_trait;
use selencode::agent::plan::TurnMode;
use selencode::agent::run_turn_ui_mode;
use selencode::agent::UiEvent;
use selencode::providers::{AssistantReply, Message, Provider, StreamEvent, ToolCall, ToolSpec, Usage};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::run_changes::{
    format_cli_changes_block, format_telegram_changes_summary, FileChangeStatus, PreRunSnapshot,
    RunChangeRecord, RunFileChange, DEFAULT_SUMMARY_MAX_FILES, MAX_RUN_CHANGES_PER_SESSION,
};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::{default_registry, Ctx};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0577_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn run_changes_tracks_added_modified_deleted_binary_and_restores_byte_identical() {
    let ws = temp_dir("track-restore");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "9router", "ds/deepseek-flash", "uji changes")
        .unwrap();

    // Keadaan awal workspace sebelum run
    let orig_keep = b"tetap utuh\n".to_vec();
    let orig_edit = b"baris 1\nbaris lama\nbaris 3\n".to_vec();
    let orig_del = b"hapus baris 1\nhapus baris 2\n".to_vec();
    let orig_bin: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0x03];

    std::fs::write(ws.join("keep.txt"), &orig_keep).unwrap();
    std::fs::write(ws.join("edit_me.txt"), &orig_edit).unwrap();
    std::fs::write(ws.join("delete_me.txt"), &orig_del).unwrap();
    std::fs::write(ws.join("asset.bin"), &orig_bin).unwrap();

    // Provider tiruan yang mengedit `edit_me.txt`, membuat `sub/created.txt`,
    // lalu pada panggilan kedua menghapus `delete_me.txt` & membuat berkas biner `new.bin`.
    struct MutateWsProv {
        step: AtomicUsize,
        ws: PathBuf,
    }
    #[async_trait]
    impl Provider for MutateWsProv {
        fn model_name(&self) -> &str {
            "ds/deepseek-flash"
        }
        async fn stream_chat(
            &self,
            _msgs: &[Message],
            _tools: &[ToolSpec],
            _tx: mpsc::Sender<StreamEvent>,
        ) -> anyhow::Result<AssistantReply> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(AssistantReply {
                    text: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            id: "tc_edit".into(),
                            name: "edit_file".into(),
                            args: json!({
                                "path": "edit_me.txt",
                                "old": "baris lama",
                                "new": "baris baru A\nbaris baru B"
                            }),
                        },
                        ToolCall {
                            id: "tc_add".into(),
                            name: "write_file".into(),
                            args: json!({
                                "path": "sub/created.txt",
                                "content": "satu\ndua\ntiga\n"
                            }),
                        },
                    ],
                    finish_reason: Some("tool_calls".into()),
                    usage: Some(Usage {
                        input_tokens: 1_000,
                        output_tokens: 60,
                        ..Default::default()
                    }),
                })
            } else {
                // Simulasikan aksi shell/eksternal di tengah run: hapus `delete_me.txt` & buat `new.bin`
                std::fs::remove_file(self.ws.join("delete_me.txt")).unwrap();
                std::fs::write(self.ws.join("new.bin"), [0x00, 0xFF, 0x10, 0x20, 0x30]).unwrap();
                Ok(AssistantReply {
                    text: "Perubahan selesai diterapkan.".into(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".into()),
                    usage: Some(Usage {
                        input_tokens: 1_200,
                        output_tokens: 30,
                        ..Default::default()
                    }),
                })
            }
        }
    }

    let prov: Arc<dyn Provider> = Arc::new(MutateWsProv {
        step: AtomicUsize::new(0),
        ws: ws.clone(),
    });
    let reg = default_registry();
    let mut ctx = Ctx::new(ws.clone(), true).with_store(store.clone(), sid.clone());
    ctx.active_run_id = Some("run-test-v0577".into());

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiEvent>(64);
    let collector = tokio::spawn(async move {
        let mut infos = Vec::new();
        while let Some(ev) = ui_rx.recv().await {
            if let UiEvent::Info(s) = ev {
                infos.push(s);
            }
        }
        infos
    });

    let mut msgs = Vec::new();
    let _ = run_turn_ui_mode(
        prov,
        &reg,
        &ctx,
        &mut msgs,
        "Ubah edit_me.txt, buat sub/created.txt, hapus delete_me.txt.",
        6,
        ui_tx,
        TurnMode::Execute,
    )
    .await
    .unwrap();
    let cli_infos = collector.await.unwrap();

    // 1. Verifikasi ringkasan di SQLite cocok persis dengan perubahan nyata
    let summary = store
        .get_run_change_summary("run-test-v0577")
        .unwrap()
        .expect("run_changes wajib tersimpan di SQLite");
    assert_eq!(summary.file_count, 4);
    // edit_me.txt: +2 -1; sub/created.txt: +3 -0; delete_me.txt: +0 -2; new.bin: biner (+0 -0)
    assert_eq!(summary.added_lines, 5);
    assert_eq!(summary.removed_lines, 3);
    assert!(summary.restored_at.is_none());

    let by_path = |p: &str| summary.files.iter().find(|f| f.rel_path == p).unwrap();
    let f_edit = by_path("edit_me.txt");
    assert_eq!(f_edit.status, FileChangeStatus::Modified);
    assert_eq!((f_edit.added_lines, f_edit.removed_lines), (2, 1));
    assert!(!f_edit.is_binary);

    let f_add = by_path("sub/created.txt");
    assert_eq!(f_add.status, FileChangeStatus::Added);
    assert_eq!((f_add.added_lines, f_add.removed_lines), (3, 0));

    let f_del = by_path("delete_me.txt");
    assert_eq!(f_del.status, FileChangeStatus::Deleted);
    assert_eq!((f_del.added_lines, f_del.removed_lines), (0, 2));

    let f_bin = by_path("new.bin");
    assert_eq!(f_bin.status, FileChangeStatus::Added);
    assert!(f_bin.is_binary);
    assert_eq!(f_bin.after_size, 5);
    assert_eq!((f_bin.added_lines, f_bin.removed_lines), (0, 0));

    // Berkas tak berubah tidak boleh masuk daftar
    assert!(!summary.files.iter().any(|f| f.rel_path == "keep.txt"));
    assert!(!summary.files.iter().any(|f| f.rel_path == "asset.bin"));

    // 2. Verifikasi diff untuk edit, tambah, hapus, dan biner
    let diff_edit = store
        .get_run_file_diff("run-test-v0577", "edit_me.txt")
        .unwrap()
        .unwrap();
    let diff_edit_txt = diff_edit.diff.as_deref().unwrap();
    assert!(diff_edit_txt.contains("-baris lama"));
    assert!(diff_edit_txt.contains("+baris baru A"));
    assert!(diff_edit_txt.contains("+baris baru B"));

    let diff_add = store
        .get_run_file_diff("run-test-v0577", "sub/created.txt")
        .unwrap()
        .unwrap();
    assert!(diff_add.diff.as_deref().unwrap().contains("--- /dev/null"));
    assert!(diff_add.diff.as_deref().unwrap().contains("+dua"));

    let diff_del = store
        .get_run_file_diff("run-test-v0577", "delete_me.txt")
        .unwrap()
        .unwrap();
    assert!(diff_del.diff.as_deref().unwrap().contains("+++ /dev/null"));
    assert!(diff_del.diff.as_deref().unwrap().contains("-hapus baris 1"));

    let diff_bin = store
        .get_run_file_diff("run-test-v0577", "new.bin")
        .unwrap()
        .unwrap();
    assert!(diff_bin.is_binary);
    assert!(diff_bin.diff.is_none());

    // 3. Verifikasi blok CLI dipancarkan otomatis di akhir giliran CLI
    assert!(
        cli_infos.iter().any(|s| s.contains("Perubahan berkas (4 berkas · +5 −3)") && s.contains("/diff")),
        "CLI wajib memancarkan blok ringkasan perubahan berkas: {cli_infos:?}"
    );

    // 4. Verifikasi ringkasan Telegram teks polos (tanpa diff)
    let tg_txt = format_telegram_changes_summary(&summary, DEFAULT_SUMMARY_MAX_FILES).unwrap();
    assert!(tg_txt.contains("Perubahan berkas: 4 berkas (+5 -3)"));
    assert!(tg_txt.contains("[baru] sub/created.txt (+3 -0)"));
    assert!(tg_txt.contains("[dihapus] delete_me.txt (+0 -2)"));
    assert!(tg_txt.contains("biner"));
    assert!(!tg_txt.contains("@@"));

    // 5. Pulihkan run -> isi folder wajib kembali BYTE-IDENTIK ke sebelum run!
    let rep = store
        .restore_run_changes("run-test-v0577", Some(&ws))
        .unwrap();
    assert!(rep.restored_files.contains(&"edit_me.txt".to_string()));
    assert!(rep.recreated_files.contains(&"delete_me.txt".to_string()));
    assert!(rep.removed_files.contains(&"sub/created.txt".to_string()));
    assert!(rep.removed_files.contains(&"new.bin".to_string()));

    assert_eq!(std::fs::read(ws.join("keep.txt")).unwrap(), orig_keep);
    assert_eq!(std::fs::read(ws.join("edit_me.txt")).unwrap(), orig_edit);
    assert_eq!(std::fs::read(ws.join("delete_me.txt")).unwrap(), orig_del);
    assert_eq!(std::fs::read(ws.join("asset.bin")).unwrap(), orig_bin);
    assert!(!ws.join("sub/created.txt").exists());
    assert!(!ws.join("sub").exists(), "direktori kosong buatan run wajib ikut dibersihkan");
    assert!(!ws.join("new.bin").exists());

    // Ringkasan kini menandai sudah dipulihkan, dan pemulihan kedua ditolak aman
    let after_restore = store.get_run_change_summary("run-test-v0577").unwrap().unwrap();
    assert!(after_restore.restored_at.is_some());
    assert!(store.restore_run_changes("run-test-v0577", Some(&ws)).is_err());

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn retention_policy_and_10_line_summary_truncation_hold() {
    let ws = temp_dir("retention");
    let store = Store::open_at(&ws.join("selen.db")).unwrap();
    let sid = store
        .create_session(&ws.to_string_lossy(), "9router", "ds/deepseek-flash", "retensi")
        .unwrap();

    // Simpan 45 run -> kebijakan retensi 40 run per sesi wajib memangkas yang tertua!
    for i in 1..=45 {
        let rec = RunChangeRecord {
            run_id: format!("run-{i:03}"),
            session_id: sid.clone(),
            turn_id: i,
            cwd: ws.to_string_lossy().to_string(),
            file_count: 1,
            added_lines: 1,
            removed_lines: 0,
            created_at: format!("2026-12-07T10:{:02}:00Z", i),
            files: vec![RunFileChange {
                rel_path: format!("f{i}.txt"),
                abs_path: ws.join(format!("f{i}.txt")).to_string_lossy().to_string(),
                status: FileChangeStatus::Added,
                is_binary: false,
                added_lines: 1,
                removed_lines: 0,
                before_size: 0,
                after_size: 5,
                before_existed: false,
                before_content: None,
                after_content: Some(b"halo\n".to_vec()),
            }],
        };
        store.save_run_changes(&rec).unwrap();
    }
    let kept = store.list_session_run_changes(&sid).unwrap();
    assert_eq!(kept.len(), MAX_RUN_CHANGES_PER_SESSION as usize);
    assert!(store.get_run_change_summary("run-001").unwrap().is_none());
    assert!(store.get_run_change_summary("run-045").unwrap().is_some());

    // Uji pelipatan >10 berkas pada CLI & Telegram
    let many_files: Vec<RunFileChange> = (1..=14)
        .map(|i| RunFileChange {
            rel_path: format!("src/file_{i:02}.rs"),
            abs_path: ws.join(format!("src/file_{i:02}.rs")).to_string_lossy().to_string(),
            status: FileChangeStatus::Modified,
            is_binary: false,
            added_lines: 2,
            removed_lines: 1,
            before_size: 10,
            after_size: 15,
            before_existed: true,
            before_content: Some(b"a\n".to_vec()),
            after_content: Some(b"b\nc\n".to_vec()),
        })
        .collect();
    let big_rec = RunChangeRecord {
        run_id: "run-many".into(),
        session_id: sid.clone(),
        turn_id: 99,
        cwd: ws.to_string_lossy().to_string(),
        file_count: 14,
        added_lines: 28,
        removed_lines: 14,
        created_at: "2026-12-07T11:00:00Z".into(),
        files: many_files,
    };
    let big_sum = big_rec.to_summary();
    let cli_blk = format_cli_changes_block(&big_sum, DEFAULT_SUMMARY_MAX_FILES).unwrap();
    assert!(cli_blk.contains("…dan 4 berkas lain"), "{cli_blk}");
    let tg_blk = format_telegram_changes_summary(&big_sum, DEFAULT_SUMMARY_MAX_FILES).unwrap();
    assert!(tg_blk.contains("...dan 4 berkas lain"), "{tg_blk}");

    // Parser `/diff`
    assert_eq!(parse_slash_command("/diff"), SlashCommand::Diff(None));
    assert_eq!(
        parse_slash_command("/diff src/app.js"),
        SlashCommand::Diff(Some("src/app.js".into()))
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn web_api_serves_run_changes_diff_restore_and_moonlit_sheet_assets() {
    let ws = temp_dir("web-changes");
    std::fs::write(ws.join("index.html"), "<h1>Lama</h1>\n").unwrap();
    std::fs::write(ws.join("obsolete.txt"), "akan dihapus\n").unwrap();

    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let sid = store
        .create_session(&ws.to_string_lossy(), "9router", "ds/deepseek-flash", "uji web panel")
        .unwrap();

    struct MutatingWebExec {
        store: Arc<Store>,
    }
    #[async_trait]
    impl WebChatExecutor for MutatingWebExec {
        async fn run_chat(
            &self,
            req: WebChatRequest,
            events: mpsc::Sender<WebStreamEvent>,
            _approvals: mpsc::Sender<ApprovalRequest>,
        ) {
            let sid_out = req.session_id.unwrap_or_else(|| "sess-web".into());
            let _ = events
                .send(WebStreamEvent::Start {
                    run_id: req.run_id.clone(),
                    session_id: sid_out.clone(),
                })
                .await;
            let pre = PreRunSnapshot::capture(&req.cwd);
            std::fs::write(req.cwd.join("index.html"), "<h1>Baru</h1>\n<p>Moonlit</p>\n").unwrap();
            std::fs::write(req.cwd.join("style.css"), "body { color: #eceef2; }\n").unwrap();
            std::fs::remove_file(req.cwd.join("obsolete.txt")).unwrap();
            let rec = pre.diff_against_disk(&req.run_id, &sid_out, 1, &[]);
            self.store.save_run_changes(&rec).unwrap();
            let _ = events
                .send(WebStreamEvent::Done {
                    session_id: sid_out,
                    final_text: "Berhasil diperbarui.".into(),
                })
                .await;
        }
    }

    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "9router".into(),
        active_model: "ds/deepseek-flash".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ds/deepseek-flash".into(),
            label: "ds/deepseek-flash".into(),
        }],
    };
    let srv = start_web_server(
        cfg,
        store.clone(),
        Arc::new(MutatingWebExec {
            store: store.clone(),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", srv.addr);
    let client = reqwest::Client::new();

    // 1. Jalankan chat stream & pastikan event `done` memuat `runChanges`
    let sse_text = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "Perbarui landing page",
            "sessionId": sid,
            "cwd": ws,
            "autoApprove": true
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let done_json: Value = sse_text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|raw| serde_json::from_str::<Value>(raw.trim()).ok())
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("done"))
        .expect("SSE wajib memancarkan event done");
    let run_id = done_json["runId"].as_str().unwrap().to_string();
    assert_eq!(done_json["runChanges"]["fileCount"], json!(3));
    assert_eq!(done_json["runChanges"]["addedLines"], json!(3));
    assert_eq!(done_json["runChanges"]["removedLines"], json!(2));

    // 2. GET /api/runs/:runId/changes
    let ch_resp: Value = client
        .get(format!("{base}/api/runs/{run_id}/changes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ch_resp["ok"], json!(true));
    assert_eq!(ch_resp["changes"]["fileCount"], json!(3));

    // 3. GET /api/runs/:runId/diff?path=index.html & blokir traversal
    let diff_resp: Value = client
        .get(format!("{base}/api/runs/{run_id}/diff?path=index.html"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(diff_resp["ok"], json!(true));
    let diff_str = diff_resp["diff"]["diff"].as_str().unwrap();
    assert!(diff_str.contains("-<h1>Lama</h1>"));
    assert!(diff_str.contains("+<h1>Baru</h1>"));

    let trav_status = client
        .get(format!("{base}/api/runs/{run_id}/diff?path=../etc/passwd"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(trav_status.as_u16(), 403);

    // 4. GET /api/sessions/:sid menyertakan `runChanges`
    let sess_resp: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess_resp["session"]["runChanges"].as_array().unwrap().len(), 1);

    // 5. POST /api/runs/:runId/restore mengembalikan folder byte-identik
    let rest_resp: Value = client
        .post(format!("{base}/api/runs/{run_id}/restore"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rest_resp["ok"], json!(true));
    assert!(rest_resp["changes"]["restoredAt"].as_str().is_some());
    assert_eq!(std::fs::read_to_string(ws.join("index.html")).unwrap(), "<h1>Lama</h1>\n");
    assert_eq!(std::fs::read_to_string(ws.join("obsolete.txt")).unwrap(), "akan dihapus\n");
    assert!(!ws.join("style.css").exists());

    // 6. Verifikasi aset Moonlit tertanam di webui-spa.bin disajikan publik
    let html = client.get(format!("{base}/")).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("/_app/selen-changes.css"));
    assert!(html.contains("/_app/selen-changes.js"));

    let css = client
        .get(format!("{base}/_app/selen-changes.css"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(css.contains("max-height: min(68dvh"));
    assert!(css.contains("width: min(420px"));

    let js = client
        .get(format!("{base}/_app/selen-changes.js"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(js.contains("Pulihkan run ini"));
    assert!(js.contains("selen:run-changes"));

    let _ = std::fs::remove_dir_all(&ws);
}
