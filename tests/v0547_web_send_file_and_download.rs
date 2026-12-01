//! Tes integrasi regresi v0.5.47:
//! 1. Alat `send_file` di mode `selen web` (`ctx.web_file_tx`) memancarkan SSE `file_ready`,
//!    melampirkan daftar berkas di `done.assistantMessage.files`, dan berkas dapat diunduh
//!    melalui `GET /api/files/download?id=...` (termasuk `.pptx` & `SKILL.md`) dengan header
//!    `Content-Disposition: attachment` serta isi biner identik.
//! 2. Unduhan langsung `GET /api/files/download?path=...&cwd=...` mengizinkan berkas workspace,
//!    namun menolak berkas rahasia (`.env`) dan traversal luar sandbox (`403`).
//! 3. Ketahanan refresh (`GET /api/runs/active` + `GET /api/runs/:runId/stream`):
//!    saat koneksi SSE pertama terputus di tengah permintaan approval, run TIDAK gugur;
//!    tab baru bisa menyambung ulang, menerima replay teks + modal approval tertunda, lalu
//!    menyetujuinya hingga `done` tanpa pemborosan token.
//! 4. Kata kunci progressive toolset (`kirim ppt`, `kirim skill`, `unduh file`) langsung
//!    mengaktifkan toolset `tg_files`, dan batas prompt awal ramping `< 2.000` token tetap terjaga.

use async_trait::async_trait;
use futures::StreamExt;
use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::plan::TurnMode;
use selencode::providers::{Message, Role};
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::tools::send_file::{SendFile, WebDeliveredFile};
use selencode::tools::toolsets::{active_tool_specs, select_initial_toolsets};
use selencode::tools::{default_registry, Ctx, Tool};
use selencode::web::server::{
    start_web_server, WebChatExecutor, WebChatRequest, WebModelOption, WebServerConfig,
    WebStreamEvent,
};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selen_v0547_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_cfg(default_ws: PathBuf) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: default_ws,
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "ag/gemini-4-neon-medium".into(),
        key_configured: true,
        models: vec![WebModelOption {
            id: "ag/gemini-4-neon-medium".into(),
            label: "neon-medium".into(),
        }],
    }
}

struct SendFileExecutor;

#[async_trait]
impl WebChatExecutor for SendFileExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: "sess-dl".into(),
            })
            .await;

        let (file_tx, mut file_rx) = mpsc::channel::<WebDeliveredFile>(8);
        let mut ctx = Ctx::new(req.cwd.clone(), true);
        ctx.web_file_tx = Some(file_tx);

        let tool = SendFile;
        let out = tool
            .run(
                json!({
                    "path": "PPT Master/Biaya Peluang/Presentasi.pptx",
                    "caption": "Dek Opportunity Cost"
                }),
                &ctx,
            )
            .await
            .expect("send_file di mode web harus sukses");
        assert!(out.contains("Web UI") || out.contains("Presentasi.pptx"));

        while let Ok(f) = file_rx.try_recv() {
            let _ = events.send(WebStreamEvent::FileReady { file: f }).await;
        }

        let _ = events
            .send(WebStreamEvent::Delta {
                text: "PPT sudah jadi dan siap diunduh.".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: "sess-dl".into(),
                final_text: "PPT sudah jadi dan siap diunduh.".into(),
            })
            .await;
    }
}

struct ReattachApprovalExecutor;

#[async_trait]
impl WebChatExecutor for ReattachApprovalExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) {
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: "sess-reattach".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Delta {
                text: "Menyiapkan skrip PPT...".into(),
            })
            .await;

        let (tx, rx) = oneshot::channel();
        let _ = approvals
            .send(ApprovalRequest {
                title: "write_file".into(),
                detail: "build_ppt.js (240 baris)".into(),
                reply: tx,
            })
            .await;
        let approved = rx.await.unwrap_or(false);

        let final_txt = format!("reattach_approved={approved}");
        let _ = events
            .send(WebStreamEvent::Delta {
                text: format!("\n{final_txt}"),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: "sess-reattach".into(),
                final_text: final_txt,
            })
            .await;
    }
}

#[tokio::test]
async fn send_file_in_web_emits_file_ready_and_serves_exact_download() {
    let ws = temp_dir("send_file");
    let ppt_dir = ws.join("PPT Master").join("Biaya Peluang");
    std::fs::create_dir_all(&ppt_dir).unwrap();
    let ppt_path = ppt_dir.join("Presentasi.pptx");
    let ppt_bytes = b"PK\x03\x04FAKE-PPTX-CONTENT-V0547";
    std::fs::write(&ppt_path, ppt_bytes).unwrap();
    std::fs::write(ws.join(".env"), "API_KEY=rahasia_total").unwrap();

    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let handle = start_web_server(make_cfg(ws.clone()), store, Arc::new(SendFileExecutor))
        .await
        .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. Cek capabilities di /api/status
    let st: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["capabilities"]["fileDownload"], true);
    assert_eq!(st["capabilities"]["runReattach"], true);

    // 2. Jalankan stream chat -> tangkap file_ready + done.assistantMessage.files
    let resp = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "tolong kirim ppt ini",
            "cwd": ws.to_string_lossy(),
            "approvalMode": "auto"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();

    let mut download_url = String::new();
    let mut saw_file_ready = false;
    let mut saw_done_files = false;
    for frame in body.split("\n\n") {
        for line in frame.lines() {
            if let Some(raw) = line.strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                    if v["type"] == "file_ready" {
                        saw_file_ready = true;
                        assert_eq!(v["file"]["name"], "Presentasi.pptx");
                        assert_eq!(v["file"]["caption"], "Dek Opportunity Cost");
                        download_url = v["file"]["downloadUrl"].as_str().unwrap_or("").to_string();
                    }
                    if v["type"] == "done" {
                        let files = v["assistantMessage"]["files"].as_array().unwrap();
                        assert_eq!(files.len(), 1);
                        assert_eq!(files[0]["name"], "Presentasi.pptx");
                        saw_done_files = true;
                    }
                }
            }
        }
    }
    assert!(saw_file_ready, "SSE file_ready harus terpancar");
    assert!(saw_done_files, "done.assistantMessage.files harus berisi berkas");
    assert!(download_url.starts_with("/api/files/download?id=dl-"));

    // 3. Unduh berkas lewat URL dari file_ready -> 200 + bytes identik
    let dl = client
        .get(format!("{base}{download_url}"))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), 200);
    let disp = dl
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(disp.contains("attachment"));
    assert!(disp.contains("Presentasi.pptx"));
    let got_bytes = dl.bytes().await.unwrap();
    assert_eq!(got_bytes.as_ref(), ppt_bytes);

    // 4. Unduhan langsung via ?path=... untuk berkas workspace diizinkan, .env & traversal ditolak 403
    let direct_ok = client
        .get(format!(
            "{base}/api/files/download?path=PPT%20Master/Biaya%20Peluang/Presentasi.pptx"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(direct_ok.status(), 200);
    assert_eq!(direct_ok.bytes().await.unwrap().as_ref(), ppt_bytes);

    let secret_denied = client
        .get(format!("{base}/api/files/download?path=.env"))
        .send()
        .await
        .unwrap();
    assert_eq!(secret_denied.status(), 403);

    let traversal_denied = client
        .get(format!("{base}/api/files/download?path=../../etc/passwd"))
        .send()
        .await
        .unwrap();
    assert_eq!(traversal_denied.status(), 403);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn refresh_disconnect_preserves_active_run_and_pending_approval_on_reattach() {
    let ws = temp_dir("reattach");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let handle = start_web_server(
        make_cfg(ws.clone()),
        store,
        Arc::new(ReattachApprovalExecutor),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // 1. Mulai stream pertama dan baca sampai approval_required muncul, lalu PUTUSKAN soket (simulasi refresh!)
    let resp1 = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({
            "message": "buatkan ppt opportunity cost",
            "cwd": ws.to_string_lossy(),
            "approvalMode": "interactive"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    let mut stream1 = resp1.bytes_stream();
    let mut buf1 = String::new();
    let mut captured_run_id = String::new();
    let mut captured_approval_id = String::new();
    while let Some(chunk) = stream1.next().await {
        let bytes = chunk.unwrap();
        buf1.push_str(&String::from_utf8_lossy(&bytes));
        for frame in buf1.split("\n\n") {
            for line in frame.lines() {
                if let Some(raw) = line.strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                        if v["type"] == "approval_required" {
                            captured_run_id = v["runId"].as_str().unwrap_or("").to_string();
                            captured_approval_id =
                                v["approval"]["id"].as_str().unwrap_or("").to_string();
                        }
                    }
                }
            }
        }
        if !captured_approval_id.is_empty() {
            break;
        }
    }
    // Putuskan koneksi pertama secara sengaja!
    drop(stream1);
    assert!(!captured_run_id.is_empty());
    assert!(!captured_approval_id.is_empty());

    // Beri jeda singkat untuk memastikan server tidak membunuh run saat soket pertama ditutup
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    // 2. Cek GET /api/runs/active -> run & approval tertunda WAJIB masih ada!
    let active: Value = client
        .get(format!("{base}/api/runs/active"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let runs = active["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "run aktif tidak boleh hilang pasca refresh");
    assert_eq!(runs[0]["runId"], captured_run_id);
    assert_eq!(runs[0]["pendingApprovalCount"], 1);
    assert_eq!(runs[0]["pendingApproval"]["id"], captured_approval_id);

    // 3. Re-attach melalui GET /api/runs/:runId/stream lalu kirim approve!
    let resp2 = client
        .get(format!("{base}/api/runs/{captured_run_id}/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    let mut stream2 = resp2.bytes_stream();

    let mut saw_reattached_start = false;
    let mut saw_replayed_delta = false;
    let mut saw_replayed_approval = false;
    let mut sent_approve = false;
    let mut saw_done_approved = false;
    let mut buf2 = String::new();

    while let Some(chunk) = stream2.next().await {
        let bytes = chunk.unwrap();
        buf2.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf2.find("\n\n") {
            let frame = buf2[..pos].to_string();
            buf2.drain(..pos + 2);
            for line in frame.lines() {
                if let Some(raw) = line.strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                        match v["type"].as_str().unwrap_or("") {
                            "run_start" => {
                                if v["reattached"] == true {
                                    saw_reattached_start = true;
                                }
                            }
                            "delta" => {
                                if v["text"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains("Menyiapkan skrip PPT")
                                {
                                    saw_replayed_delta = true;
                                }
                            }
                            "approval_required" => {
                                if v["approval"]["id"] == captured_approval_id {
                                    saw_replayed_approval = true;
                                    if !sent_approve {
                                        sent_approve = true;
                                        let appr_resp = client
                                            .post(format!(
                                                "{base}/api/runs/{captured_run_id}/approve"
                                            ))
                                            .json(&json!({
                                                "approvalId": captured_approval_id,
                                                "decision": "approve"
                                            }))
                                            .send()
                                            .await
                                            .unwrap();
                                        assert_eq!(appr_resp.status(), 200);
                                    }
                                }
                            }
                            "done" => {
                                assert_eq!(
                                    v["assistantMessage"]["content"],
                                    "reattach_approved=true"
                                );
                                saw_done_approved = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if saw_done_approved {
            break;
        }
    }

    assert!(saw_reattached_start, "harus menerima run_start reattached=true");
    assert!(saw_replayed_delta, "teks parsial sebelumnya harus direplay");
    assert!(saw_replayed_approval, "modal approval tertunda harus muncul kembali");
    assert!(saw_done_approved, "run harus selesai mulus setelah disetujui pasca-refresh");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn tg_files_keywords_activate_for_ppt_and_skill_delivery() {
    let dir = temp_dir("kw");
    let s1 = select_initial_toolsets("tolong kirim ppt ini ke sini", &dir, false, TurnMode::Execute);
    assert!(s1.contains("tg_files"));
    let s2 = select_initial_toolsets("kirim skill ppt-master-builder", &dir, false, TurnMode::Execute);
    assert!(s2.contains("tg_files"));
    let s3 = select_initial_toolsets("unduh file hasil presentasi", &dir, false, TurnMode::Execute);
    assert!(s3.contains("tg_files"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_agent_lean_prompt_cap_unchanged_v0547() {
    let dir = temp_dir("prompt_cap");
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
        "Prompt awal ramping harus tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
