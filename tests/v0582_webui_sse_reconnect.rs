//! Uji otomatis SelenCode v0.5.82 — Pemulihan `selen web` saat `network error` / stream SSE terputus:
//! 1. Verifikasi bundle `assets/webui-spa.bin` memuat patch auto-reattach `__selenRecoverStream`
//!    + `__selenHydrateSession` + reset buffer saat `run_start` (`p.reattached`) agar jawaban/proses
//!    live tidak lenyap saat koneksi jaringan kedip atau proxy memutus SSE sebelum `done`.
//! 2. Uji nyata server `selen web` lokal: klien memutus koneksi TCP di tengah streaming `/api/chat/stream`
//!    (simulasi `network error`), lalu menyambung ulang ke `/api/runs/:id/stream` — baik saat run
//!    masih berjalan maupun setelah run selesai — dan tetap menerima teks lengkap + event `done`.

use async_trait::async_trait;
use selencode::security::ApprovalRequest;
use selencode::store::Store;
use selencode::web::server::{
    start_web_server_with_config, WebChatExecutor, WebChatRequest, WebServerConfig, WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selencode_v0582_{tag}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn v0582_webui_spa_contains_resilient_sse_reconnect_and_hydration() {
    let node_bytes = ui_assets::lookup_embedded("/_app/immutable/nodes/2.CsDuP7Aq.js")
        .expect("SPA node bundle harus tersedia di assets/webui-spa.bin");
    let js = std::str::from_utf8(node_bytes).expect("JS bundle harus valid UTF-8");

    assert!(js.contains("/*__SELEN_RECONNECT_V0582__*/"));
    assert!(js.contains("async function __selenRecoverStream("));
    assert!(js.contains("async function __selenHydrateSession("));
    assert!(js.contains("Koneksi terputus sementara — menyambung ulang"));
    assert!(js.contains("assistant-partial-"));
    // Pastikan `run_start` reattach mereset buffer live sebelum replay agar tidak duplikat.
    assert!(js.contains(r#"p.reattached&&(d(Pe,!0),d(ie,""),d(he,"")"#));
}

struct SlowStreamingExec;

#[async_trait]
impl WebChatExecutor for SlowStreamingExec {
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
        let _ = events
            .send(WebStreamEvent::Delta {
                text: "Bagian-1 sebelum putus. ".into(),
            })
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        let _ = events
            .send(WebStreamEvent::Delta {
                text: "Bagian-2 sesudah reconnect!".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: sid,
                final_text: "Bagian-1 sebelum putus. Bagian-2 sesudah reconnect!".into(),
            })
            .await;
    }
}

async fn read_http_stream_until(stream: &mut TcpStream, stop_substr: Option<&str>) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(300),
            stream.read(&mut chunk),
        )
        .await
        {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(needle) = stop_substr {
                    if text.contains(needle) {
                        break;
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                if stop_substr.is_none() && !buf.is_empty() {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

#[tokio::test]
async fn v0582_mid_stream_tcp_drop_recovers_full_answer_on_reattach_and_post_done() {
    let ws = temp_dir("web-reattach");
    let store = Arc::new(Store::open_at(&ws.join("selen.db")).unwrap());
    let cfg = WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws.clone(),
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: None,
        ui_dir: None,
        active_provider: "mock".into(),
        active_model: "mock-v0582".into(),
        key_configured: true,
        models: Vec::new(),
    };
    let srv = start_web_server_with_config(
        cfg,
        store,
        Arc::new(SlowStreamingExec),
        Arc::new(std::sync::Mutex::new(selencode::config::Config::empty())),
        None,
    )
    .await
    .expect("server web lokal harus berhasil berjalan");
    let addr = srv.addr;

    // 1. Buka POST /api/chat/stream lalu PUTUSKAN soket TCP tepat setelah `Bagian-1` diterima!
    let body = json!({"message": "tes reconnect"}).to_string();
    let mut s1 = TcpStream::connect(addr).await.unwrap();
    let req1 = format!(
        "POST /api/chat/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    s1.write_all(req1.as_bytes()).await.unwrap();
    let part1 = read_http_stream_until(&mut s1, Some("Bagian-1 sebelum putus.")).await;
    drop(s1); // Simulasi `network error` / putus TCP di tengah jalan!

    // Ekstrak `runId` dari event `run_start` yang sudah masuk sebelum putus.
    let run_id = part1
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<serde_json::Value>(d.trim()).ok())
        .find_map(|v| {
            (v.get("type").and_then(|t| t.as_str()) == Some("run_start"))
                .then(|| v.get("runId").and_then(|r| r.as_str()).map(str::to_string))
                .flatten()
        })
        .expect("event run_start harus memuat runId sebelum koneksi putus");

    // 2. Sambung ulang via GET /api/runs/:runId/stream — wajib menerima `reattached: true`,
    //    `Bagian-1`, `Bagian-2`, dan event terminal `done` secara utuh!
    let mut s2 = TcpStream::connect(addr).await.unwrap();
    let req2 = format!(
        "GET /api/runs/{run_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    s2.write_all(req2.as_bytes()).await.unwrap();
    let reattached = read_http_stream_until(&mut s2, Some("\"type\":\"done\"")).await;
    assert!(reattached.contains("\"reattached\":true"), "{reattached}");
    assert!(reattached.contains("Bagian-1 sebelum putus."), "{reattached}");
    assert!(reattached.contains("Bagian-2 sesudah reconnect!"), "{reattached}");
    assert!(reattached.contains("\"type\":\"done\""), "{reattached}");

    // 3. Reattach SETELAH run sudah selesai (simulasi HP sempat offline sampai run rampung)
    //    juga wajib tetap memutar ulang jawaban akhir & event `done`!
    let mut s3 = TcpStream::connect(addr).await.unwrap();
    s3.write_all(req2.as_bytes()).await.unwrap();
    let post_done = read_http_stream_until(&mut s3, Some("\"type\":\"done\"")).await;
    assert!(post_done.contains("Bagian-2 sesudah reconnect!"), "{post_done}");
    assert!(post_done.contains("\"type\":\"done\""), "{post_done}");

    srv.shutdown().await;
    let _ = std::fs::remove_dir_all(&ws);
}
