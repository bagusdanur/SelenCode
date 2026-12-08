//! Uji otomatis SelenCode v0.5.83 — Perbaikan `/undo` di Semua Jalur + Restore Panel Web + Penutup Run Web Abnormal:
//! 1. Cacat 1: `selen run --plain "/undo"` dan `selen run "/undo"` dicegat harness (0 panggilan LLM,
//!    memulihkan berkas edit + buat + hapus-lewat-shell secara byte-identik dari `run_changes`,
//!    mencatat `restored_at`), sedangkan perintah garis-miring tak dikenal (`/ngawur`, `/undo2`)
//!    ditolak harness dengan pesan jelas & status keluar non-nol tanpa menyentuh model.
//!    Path Unix multi-segmen (`/etc/nginx/nginx.conf rusak`) tetap diperlakukan sebagai prompt normal.
//! 2. Cacat 2: Satu sumber kebenaran pemulihan (`run_changes` / `run_change_files`) dipakai seragam
//!    oleh Web `POST /api/command` `"/undo"`, Web `POST /api/runs/:id/restore`, Web `POST /api/sessions/:id/restore`,
//!    Web `/api/chat/stream` `"/undo"`, dan CLI/TUI `/undo` — tanpa membaca `file_checkpoints` lama.
//! 3. Cacat 3: Akhir run web abnormal (force-cancel saat mid-tool tanpa teks parsial, executor berhenti
//!    tanpa mengirim `Done`/`Error`, `WebStreamEvent::Error`, dan shutdown server saat run aktif) selalu
//!    menutup dangling `ToolUse` dengan `TOOL_OUTCOME_UNKNOWN` dan menulis penutup sintetis jujur
//!    `[RUN_ENDED_ABNORMALLY]` ke SQLite & frame SSE.

use async_trait::async_trait;
use selencode::agent::context::TOOL_OUTCOME_UNKNOWN_CODE;
use selencode::providers::{Block, Message, Role};
use selencode::repl::{parse_slash_command, SlashCommand};
use selencode::run_changes::PreRunSnapshot;
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::web::server::{
    start_web_server_with_config, WebChatExecutor, WebChatRequest, WebServerConfig, WebStreamEvent,
    RUN_ENDED_ABNORMALLY_CODE,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selencode_v0583_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn http_post_json(addr: SocketAddr, path: &str, body: &Value) -> (u16, String) {
    let body_str = body.to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut raw)).await;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse::<u16>().ok())
        .unwrap_or(0);
    let body_out = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body_out)
}

async fn read_http_stream_until(stream: &mut TcpStream, stop_substr: Option<&str>) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        match tokio::time::timeout(deadline - now, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(needle) = stop_substr {
                    if String::from_utf8_lossy(&buf).contains(needle) {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn v0583_parse_slash_command_distinguishes_commands_from_unix_paths() {
    assert_eq!(parse_slash_command("/undo"), SlashCommand::Undo);
    assert_eq!(parse_slash_command("/ngawur"), SlashCommand::Unknown("ngawur".into()));
    assert_eq!(parse_slash_command("/undo2"), SlashCommand::Unknown("undo2".into()));
    assert_eq!(
        parse_slash_command("/etc/nginx/nginx.conf rusak"),
        SlashCommand::NotCommand
    );
    assert_eq!(
        parse_slash_command("/tmp/uji.txt tolong baca"),
        SlashCommand::NotCommand
    );
    assert_eq!(parse_slash_command("//komentar biasa"), SlashCommand::NotCommand);
}

#[test]
fn v0583_cli_run_plain_intercepts_undo_and_rejects_unknown_slash_without_llm() {
    let root = temp_dir("cli_plain");
    let ws = root.join("workspace");
    let cfg_home = root.join("empty_cfg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&cfg_home).unwrap();
    let db_path = root.join("selen.db");

    let store = Store::open_at(&db_path).unwrap();
    let cwd_str = ws.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd_str, "mock", "mock-model", "sesi uji plain undo")
        .unwrap();
    store.set_cli_last_session(&cwd_str, &sid).unwrap();

    // Siapkan keadaan awal berkas, lalu mutasikan (edit + buat + hapus-lewat-shell).
    let orig_edit = b"versi asli baris 1\nversi asli baris 2\n".to_vec();
    let orig_deleted = b"berkas penting yang dihapus via shell rm\n".to_vec();
    std::fs::write(ws.join("edit.txt"), &orig_edit).unwrap();
    std::fs::write(ws.join("hapus_shell.txt"), &orig_deleted).unwrap();

    let snap = PreRunSnapshot::capture(&ws);
    std::fs::write(ws.join("edit.txt"), b"sudah diubah oleh agent\n").unwrap();
    std::fs::write(ws.join("baru.txt"), b"berkas baru dari agent\n").unwrap();
    std::fs::remove_file(ws.join("hapus_shell.txt")).unwrap();

    let rec = snap.diff_against_disk("run-plain-u1", &sid, 1, &[]);
    store.save_run_changes(&rec).unwrap();
    assert_eq!(store.unrestored_run_changes_count(&sid).unwrap(), 1);
    drop(store);

    let bin = env!("CARGO_BIN_EXE_selen");

    // 1. Perintah slash tak dikenal pada `selen run --plain "/ngawur"` wajib ditolak harness
    //    (exit non-zero, pesan harness jelas, 0 panggilan LLM, tidak menyentuh DB pesan).
    let bad = Command::new(bin)
        .args(["run", "--plain", "/ngawur"])
        .current_dir(&ws)
        .env("SELENCODE_DB", &db_path)
        .env("HOME", &cfg_home)
        .env("USERPROFILE", &cfg_home)
        .env("APPDATA", &cfg_home)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .output()
        .expect("gagal menjalankan binary selen");
    assert!(
        !bad.status.success(),
        "perintah /ngawur wajib ditolak harness (exit non-zero)"
    );
    let bad_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        bad_combined.contains("/ngawur") && bad_combined.contains("tidak dikenal"),
        "pesan penolakan harness harus jelas, dapat: {bad_combined}"
    );

    // 2. `selen run --plain "/undo"` wajib dicegat harness, memulihkan folder byte-identik
    //    termasuk berkas terhapus via shell, mencatat `restored_at`, dengan 0 panggilan LLM.
    let undo_out = Command::new(bin)
        .args(["run", "--plain", "/undo"])
        .current_dir(&ws)
        .env("SELENCODE_DB", &db_path)
        .env("HOME", &cfg_home)
        .env("USERPROFILE", &cfg_home)
        .env("APPDATA", &cfg_home)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .output()
        .expect("gagal menjalankan selen run --plain /undo");
    let undo_stdout = String::from_utf8_lossy(&undo_out.stdout);
    let undo_stderr = String::from_utf8_lossy(&undo_out.stderr);
    assert!(
        undo_out.status.success(),
        "selen run --plain /undo harus sukses (stdout={undo_stdout}, stderr={undo_stderr})"
    );
    assert!(
        undo_stdout.contains("Undo Berhasil"),
        "keluaran /undo harus mengonfirmasi pemulihan harness: {undo_stdout}"
    );

    assert_eq!(std::fs::read(ws.join("edit.txt")).unwrap(), orig_edit);
    assert_eq!(
        std::fs::read(ws.join("hapus_shell.txt")).unwrap(),
        orig_deleted,
        "berkas yang dihapus lewat shell wajib bangkit byte-identik!"
    );
    assert!(
        !ws.join("baru.txt").exists(),
        "berkas baru buatan run wajib terhapus kembali!"
    );

    let store_after = Store::open_at(&db_path).unwrap();
    let summary = store_after
        .get_run_change_summary("run-plain-u1")
        .unwrap()
        .unwrap();
    assert!(
        summary.restored_at.is_some(),
        "restored_at wajib terisi sesudah `selen run --plain \"/undo\"`"
    );
    assert_eq!(store_after.unrestored_run_changes_count(&sid).unwrap(), 0);
    assert!(
        store_after.load_messages(&sid).unwrap().is_empty(),
        "transkrip SQLite tidak boleh berisi prompt `/undo` atau `/ngawur` ke model"
    );

    let _ = std::fs::remove_dir_all(&root);
}

struct CountingNoopExec {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl WebChatExecutor for CountingNoopExec {
    async fn run_chat(
        &self,
        _req: WebChatRequest,
        _events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn v0583_web_undo_restore_and_chat_stream_slash_interception_share_run_changes() {
    let root = temp_dir("web_restore");
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(Store::open_at(&root.join("selen.db")).unwrap());
    let cwd_str = ws.to_string_lossy().to_string();
    let sid = store
        .create_session(&cwd_str, "mock", "mock-model", "uji web restore")
        .unwrap();

    let exec_calls = Arc::new(AtomicUsize::new(0));
    let exec = Arc::new(CountingNoopExec {
        calls: Arc::clone(&exec_calls),
    });
    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        ui_dir: None,
        auth_token: None,
        active_provider: "mock".into(),
        active_model: "mock-model".into(),
        key_configured: true,
        models: Vec::new(),
    };
    let handle = start_web_server_with_config(
        cfg,
        Arc::clone(&store),
        exec,
        Arc::new(Mutex::new(selencode::config::Config::empty())),
        None,
    )
    .await
    .unwrap();
    let addr = handle.addr;

    // --- Run 1: uji `POST /api/command` `"/undo"` memakai `run_changes` (BUKAN `file_checkpoints`) ---
    let orig_a = b"konten-a-v1\n".to_vec();
    let orig_del = b"hapus-via-shell-run1\n".to_vec();
    std::fs::write(ws.join("a.txt"), &orig_a).unwrap();
    std::fs::write(ws.join("del1.txt"), &orig_del).unwrap();

    let snap1 = PreRunSnapshot::capture(&ws);
    std::fs::write(ws.join("a.txt"), b"diubah-run1\n").unwrap();
    std::fs::write(ws.join("new1.txt"), b"baru-run1\n").unwrap();
    std::fs::remove_file(ws.join("del1.txt")).unwrap();
    store
        .save_run_changes(&snap1.diff_against_disk("run-web-1", &sid, 1, &[]))
        .unwrap();

    let (st1, body1) = http_post_json(
        addr,
        "/api/command",
        &json!({ "command": "/undo", "sessionId": sid, "cwd": cwd_str }),
    )
    .await;
    assert_eq!(st1, 200);
    let v1: Value = serde_json::from_str(&body1).unwrap();
    assert_eq!(v1["ok"], true);
    assert_eq!(v1["reloadSession"], true);
    assert_eq!(v1["restoredRunId"], "run-web-1");
    assert!(v1["restoredAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(std::fs::read(ws.join("a.txt")).unwrap(), orig_a);
    assert_eq!(std::fs::read(ws.join("del1.txt")).unwrap(), orig_del);
    assert!(!ws.join("new1.txt").exists());
    assert!(store
        .get_run_change_summary("run-web-1")
        .unwrap()
        .unwrap()
        .restored_at
        .is_some());

    // --- Run 2: uji `POST /api/runs/:runId/restore` (Panel Perubahan Web) ---
    let orig_del2 = b"hapus-via-shell-run2\n".to_vec();
    std::fs::write(ws.join("del2.txt"), &orig_del2).unwrap();
    let snap2 = PreRunSnapshot::capture(&ws);
    std::fs::remove_file(ws.join("del2.txt")).unwrap();
    std::fs::write(ws.join("new2.txt"), b"baru-run2\n").unwrap();
    store
        .save_run_changes(&snap2.diff_against_disk("run-web-2", &sid, 2, &[]))
        .unwrap();

    let (st2, body2) = http_post_json(addr, "/api/runs/run-web-2/restore", &json!({})).await;
    assert_eq!(st2, 200, "POST /api/runs/:id/restore harus 200: {body2}");
    let v2: Value = serde_json::from_str(&body2).unwrap();
    assert_eq!(v2["ok"], true);
    assert!(v2["changes"]["restoredAt"].as_str().is_some());
    assert_eq!(std::fs::read(ws.join("del2.txt")).unwrap(), orig_del2);
    assert!(!ws.join("new2.txt").exists());
    assert!(store
        .get_run_change_summary("run-web-2")
        .unwrap()
        .unwrap()
        .restored_at
        .is_some());

    // --- Run 3: uji `POST /api/sessions/:id/restore` ---
    let orig_del3 = b"hapus-via-shell-run3\n".to_vec();
    std::fs::write(ws.join("del3.txt"), &orig_del3).unwrap();
    let snap3 = PreRunSnapshot::capture(&ws);
    std::fs::remove_file(ws.join("del3.txt")).unwrap();
    store
        .save_run_changes(&snap3.diff_against_disk("run-web-3", &sid, 3, &[]))
        .unwrap();

    let (st3, body3) = http_post_json(
        addr,
        &format!("/api/sessions/{sid}/restore"),
        &json!({}),
    )
    .await;
    assert_eq!(st3, 200, "POST /api/sessions/:id/restore harus 200: {body3}");
    assert_eq!(std::fs::read(ws.join("del3.txt")).unwrap(), orig_del3);
    assert!(store
        .get_run_change_summary("run-web-3")
        .unwrap()
        .unwrap()
        .restored_at
        .is_some());

    // --- Uji pencegatan slash command pada `POST /api/chat/stream` (0 panggilan executor/LLM!) ---
    let (st_bad, body_bad) = http_post_json(
        addr,
        "/api/chat/stream",
        &json!({ "message": "/ngawur", "sessionId": sid, "cwd": cwd_str }),
    )
    .await;
    assert_eq!(st_bad, 200);
    assert!(
        body_bad.contains("harnessCommand") && body_bad.contains("tidak dikenal"),
        "/api/chat/stream wajib mencegat /ngawur oleh harness: {body_bad}"
    );
    assert_eq!(
        exec_calls.load(Ordering::SeqCst),
        0,
        "perintah /ngawur di /api/chat/stream TIDAK boleh menyentuh executor/LLM"
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

enum AbnormalMode {
    HangMidTool,
    DropWithoutDone,
    EmitError,
}

struct AbnormalWebExec {
    mode: AbnormalMode,
    store: Arc<Store>,
}

#[async_trait]
impl WebChatExecutor for AbnormalWebExec {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let sid = req
            .session_id
            .unwrap_or_else(|| format!("sess-{}", uuid::Uuid::new_v4().simple()));
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;

        match self.mode {
            AbnormalMode::HangMidTool => {
                // Simulasikan agent sedang mengeksekusi tool (dangling ToolUse di SQLite,
                // belum ada teks balasan akhir) lalu run dibunuh paksa via `/cancel` atau shutdown.
                let _ = self.store.save_message(
                    &sid,
                    &Message {
                        role: Role::Assistant,
                        content: vec![Block::ToolUse {
                            id: "call_hang_1".into(),
                            name: "run_shell".into(),
                            args: json!({ "command": "node server.js" }),
                        }],
                    },
                );
                let _ = events
                    .send(WebStreamEvent::ToolEvent {
                        name: "run_shell".into(),
                        status: "running".into(),
                        summary: "node server.js".into(),
                    })
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
            AbnormalMode::DropWithoutDone => {
                let _ = events
                    .send(WebStreamEvent::Delta {
                        text: "Teks parsial sebelum executor mati mendadak.".into(),
                    })
                    .await;
                // Kembali tanpa mengirim `Done` ataupun `Error` -> memicu cabang `!emitted_terminal`.
            }
            AbnormalMode::EmitError => {
                let _ = events
                    .send(WebStreamEvent::Error {
                        message: "Simulasi kegagalan provider upstream 503".into(),
                    })
                    .await;
            }
        }
    }
}

#[tokio::test]
async fn v0583_web_abnormal_end_persists_synthetic_closing_and_tool_outcome_unknown() {
    let root = temp_dir("web_abnormal");
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let cwd_str = ws.to_string_lossy().to_string();

    // 1. Force-cancel (`POST /api/runs/:id/cancel`) saat mid-tool tanpa teks parsial.
    {
        let store = Arc::new(Store::open_at(&root.join("cancel.db")).unwrap());
        let sid = store
            .create_session(&cwd_str, "mock", "mock-model", "uji force cancel")
            .unwrap();
        let exec = Arc::new(AbnormalWebExec {
            mode: AbnormalMode::HangMidTool,
            store: Arc::clone(&store),
        });
        let cfg = WebServerConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            default_workspace: ws.clone(),
            extra_workspaces: Vec::new(),
            env_allowed_workspaces: None,
            ui_dir: None,
            auth_token: None,
            active_provider: "mock".into(),
            active_model: "mock-model".into(),
            key_configured: true,
            models: Vec::new(),
        };
        let handle = start_web_server_with_config(
            cfg,
            Arc::clone(&store),
            exec,
            Arc::new(Mutex::new(selencode::config::Config::empty())),
            None,
        )
        .await
        .unwrap();
        let addr = handle.addr;

        let body = json!({ "message": "jalan terus", "sessionId": sid, "cwd": cwd_str }).to_string();
        let req = format!(
            "POST /api/chat/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let partial_sse = read_http_stream_until(&mut s, Some("tool_event")).await;
        let run_id = partial_sse
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|j| serde_json::from_str::<Value>(j).ok())
            .find_map(|v| v.get("runId").and_then(|r| r.as_str()).map(str::to_string))
            .expect("runId harus diterima dari SSE");

        let (st_c, body_c) =
            http_post_json(addr, &format!("/api/runs/{run_id}/cancel"), &json!({})).await;
        assert_eq!(st_c, 200);
        assert!(body_c.contains(RUN_ENDED_ABNORMALLY_CODE));

        let msgs = store.load_messages(&sid).unwrap();
        let all_json = serde_json::to_string(&msgs).unwrap();
        assert!(
            all_json.contains(TOOL_OUTCOME_UNKNOWN_CODE),
            "dangling ToolUse harus ditutup dengan TOOL_OUTCOME_UNKNOWN: {all_json}"
        );
        let last = msgs.last().expect("pesan penutup wajib ada di SQLite");
        assert_eq!(last.role, Role::Assistant);
        let last_txt = serde_json::to_string(&last.content).unwrap();
        assert!(
            last_txt.contains(RUN_ENDED_ABNORMALLY_CODE),
            "penutup sintetis [RUN_ENDED_ABNORMALLY] wajib tersimpan di SQLite: {last_txt}"
        );

        handle.shutdown().await;
    }

    // 2. Executor keluar prematur tanpa `Done`/`Error` (`!emitted_terminal`).
    {
        let store = Arc::new(Store::open_at(&root.join("drop.db")).unwrap());
        let sid = store
            .create_session(&cwd_str, "mock", "mock-model", "uji executor drop")
            .unwrap();
        let exec = Arc::new(AbnormalWebExec {
            mode: AbnormalMode::DropWithoutDone,
            store: Arc::clone(&store),
        });
        let cfg = WebServerConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            default_workspace: ws.clone(),
            extra_workspaces: Vec::new(),
            env_allowed_workspaces: None,
            ui_dir: None,
            auth_token: None,
            active_provider: "mock".into(),
            active_model: "mock-model".into(),
            key_configured: true,
            models: Vec::new(),
        };
        let handle = start_web_server_with_config(
            cfg,
            Arc::clone(&store),
            exec,
            Arc::new(Mutex::new(selencode::config::Config::empty())),
            None,
        )
        .await
        .unwrap();

        let (st, body) = http_post_json(
            handle.addr,
            "/api/chat/stream",
            &json!({ "message": "uji drop", "sessionId": sid, "cwd": cwd_str }),
        )
        .await;
        assert_eq!(st, 200);
        assert!(body.contains(RUN_ENDED_ABNORMALLY_CODE));

        let msgs = store.load_messages(&sid).unwrap();
        let last = msgs.last().expect("penutup sintetis wajib tertulis di SQLite");
        assert_eq!(last.role, Role::Assistant);
        let txt = serde_json::to_string(&last.content).unwrap();
        assert!(txt.contains("Teks parsial sebelum executor mati mendadak."));
        assert!(txt.contains(RUN_ENDED_ABNORMALLY_CODE));

        handle.shutdown().await;
    }

    // 3. Executor mengirim `WebStreamEvent::Error`.
    {
        let store = Arc::new(Store::open_at(&root.join("err.db")).unwrap());
        let sid = store
            .create_session(&cwd_str, "mock", "mock-model", "uji emit error")
            .unwrap();
        let exec = Arc::new(AbnormalWebExec {
            mode: AbnormalMode::EmitError,
            store: Arc::clone(&store),
        });
        let cfg = WebServerConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            default_workspace: ws.clone(),
            extra_workspaces: Vec::new(),
            env_allowed_workspaces: None,
            ui_dir: None,
            auth_token: None,
            active_provider: "mock".into(),
            active_model: "mock-model".into(),
            key_configured: true,
            models: Vec::new(),
        };
        let handle = start_web_server_with_config(
            cfg,
            Arc::clone(&store),
            exec,
            Arc::new(Mutex::new(selencode::config::Config::empty())),
            None,
        )
        .await
        .unwrap();

        let (st, body) = http_post_json(
            handle.addr,
            "/api/chat/stream",
            &json!({ "message": "uji err", "sessionId": sid, "cwd": cwd_str }),
        )
        .await;
        assert_eq!(st, 200);
        assert!(body.contains(RUN_ENDED_ABNORMALLY_CODE));

        let msgs = store.load_messages(&sid).unwrap();
        let last = msgs.last().expect("penutup sintetis wajib tertulis di SQLite");
        assert_eq!(last.role, Role::Assistant);
        let txt = serde_json::to_string(&last.content).unwrap();
        assert!(txt.contains(RUN_ENDED_ABNORMALLY_CODE));
        assert!(txt.contains("503"));

        handle.shutdown().await;
    }

    // 4. Server dihentikan (`shutdown()`) saat run masih aktif di tengah tool.
    {
        let store = Arc::new(Store::open_at(&root.join("shutdown.db")).unwrap());
        let sid = store
            .create_session(&cwd_str, "mock", "mock-model", "uji server shutdown")
            .unwrap();
        let exec = Arc::new(AbnormalWebExec {
            mode: AbnormalMode::HangMidTool,
            store: Arc::clone(&store),
        });
        let cfg = WebServerConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            default_workspace: ws.clone(),
            extra_workspaces: Vec::new(),
            env_allowed_workspaces: None,
            ui_dir: None,
            auth_token: None,
            active_provider: "mock".into(),
            active_model: "mock-model".into(),
            key_configured: true,
            models: Vec::new(),
        };
        let handle = start_web_server_with_config(
            cfg,
            Arc::clone(&store),
            exec,
            Arc::new(Mutex::new(selencode::config::Config::empty())),
            None,
        )
        .await
        .unwrap();

        let body = json!({ "message": "uji shutdown", "sessionId": sid, "cwd": cwd_str }).to_string();
        let req = format!(
            "POST /api/chat/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let _ = read_http_stream_until(&mut s, Some("tool_event")).await;

        // Matikan server saat run masih menggantung -> penutup sintetis wajib tertulis di SQLite!
        handle.shutdown().await;

        let msgs = store.load_messages(&sid).unwrap();
        let all_json = serde_json::to_string(&msgs).unwrap();
        assert!(all_json.contains(TOOL_OUTCOME_UNKNOWN_CODE));
        let last = msgs.last().expect("penutup sintetis saat shutdown wajib ada");
        assert_eq!(last.role, Role::Assistant);
        let txt = serde_json::to_string(&last.content).unwrap();
        assert!(txt.contains(RUN_ENDED_ABNORMALLY_CODE));
        assert!(txt.contains("Server Selen Web dihentikan") || txt.contains("server Selen Web dihentikan"));
    }

    let _ = std::fs::remove_dir_all(&root);
}
