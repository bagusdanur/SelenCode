//! Uji otomatis SelenCode v0.5.68 — Paket Brief Perbaikan `selen web` Final:
//! 1. Kontrak API frontend↔server: seluruh jalur `/api/*` di bundel SPA tertanam TIDAK membalas 404.
//! 2. Halaman `/login` mandiri (Moonlit), sesi server-side S1 (cookie != token master, logout & rotasi mencabut),
//!    cookie `Secure` + 7 hari (S3), & header keamanan CSP/X-Frame-Options/HSTS (S4).
//! 3. Rate limiter anti-bypass XFF (S2) + proteksi Bearer brute-force + HTTP 413 rapi untuk body > 2 MiB (S6).
//! 4. B1: lifecycle Trace tool mengupdate entri `running` in-place (0 entri "Berjalan" yatim) + Trace riwayat +
//!    Selena Improvement menempel tepat di bawah pesan asisten pemicunya (bukan mengambang).
//! 5. B2 & B2b: tombol Stop menyimpan teks parsial + penanda `[Dibatalkan oleh pengguna]` di SQLite & respons cancel,
//!    serta mempertahankan `dbSessionId` agar tidak membelah sesi; galat provider mentah diformat manusiawi.

use async_trait::async_trait;
use regex::Regex;
use selencode::providers::{Block, Message, Role};
use selencode::store::Store;
use selencode::web::server::{
    format_human_provider_error, start_web_server, WebChatExecutor, WebChatRequest,
    WebServerConfig, WebStreamEvent,
};
use selencode::web::ui_assets;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

fn temp_dir(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "selen-v0568-{label}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn test_web_cfg(ws: PathBuf, auth_token: Option<&str>) -> WebServerConfig {
    WebServerConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        default_workspace: ws,
        extra_workspaces: Vec::new(),
        env_allowed_workspaces: None,
        auth_token: auth_token.map(str::to_string),
        ui_dir: None,
        active_provider: "router".into(),
        active_model: "mock-model".into(),
        key_configured: true,
        models: Vec::new(),
    }
}

struct B1ToolMockExecutor {
    store: Arc<Store>,
}

#[async_trait]
impl WebChatExecutor for B1ToolMockExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<selencode::security::ApprovalRequest>,
    ) {
        let cwd_s = req.cwd.to_string_lossy().to_string();
        let sid = match req.session_id {
            Some(s) if !s.trim().is_empty() => s,
            _ => self
                .store
                .create_session(&cwd_s, "router", "mock-model", "Uji B1")
                .unwrap(),
        };
        let _ = self
            .store
            .save_message(&sid, &Message::text(Role::User, &req.message));
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid.clone(),
            })
            .await;

        for (tool, arg, res) in [
            ("write_file", "halo.txt", "ok: wrote halo.txt"),
            ("run_shell", "cat halo.txt", "exit code: 0"),
            ("read_file", "halo.txt", "4 baris puisi"),
        ] {
            let _ = events
                .send(WebStreamEvent::ToolEvent {
                    name: tool.into(),
                    status: "running".into(),
                    summary: arg.into(),
                })
                .await;
            let _ = events
                .send(WebStreamEvent::ToolEvent {
                    name: tool.into(),
                    status: "done".into(),
                    summary: res.into(),
                })
                .await;
        }
        // Tambahkan 1 tool running yang tak sempat mengirim done -> wajib ditutup paksa di `done`!
        let _ = events
            .send(WebStreamEvent::ToolEvent {
                name: "search_text".into(),
                status: "running".into(),
                summary: "puisi".into(),
            })
            .await;

        let _ = self.store.save_message(
            &sid,
            &Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse {
                    id: "call-1".into(),
                    name: "write_file".into(),
                    args: json!({"path": "halo.txt"}),
                }],
            },
        );
        let _ = self.store.save_message(
            &sid,
            &Message {
                role: Role::Tool,
                content: vec![Block::ToolResult {
                    id: "call-1".into(),
                    content: "ok: wrote halo.txt".into(),
                    is_error: false,
                }],
            },
        );
        let _ = self.store.save_message(
            &sid,
            &Message::text(Role::Assistant, "Selesai: halo.txt dibuat."),
        );
        let msg_count = self.store.load_messages(&sid).unwrap().len();
        let _ = self.store.record_review_run_with_coverage(
            &sid,
            &cwd_s,
            "mock-model",
            "💾 Selena improvement: catatan uji inline",
            true,
            100,
            20,
            0,
            0,
            msg_count,
        );

        let _ = events
            .send(WebStreamEvent::Improvement {
                id: "imp-live-1".into(),
                text: "catatan uji inline".into(),
                raw_line: "💾 Selena improvement: catatan uji inline".into(),
            })
            .await;
        let _ = events
            .send(WebStreamEvent::Done {
                session_id: sid,
                final_text: "Selesai: halo.txt dibuat.".into(),
            })
            .await;
    }
}

struct B2SlowStreamExecutor {
    store: Arc<Store>,
}

#[async_trait]
impl WebChatExecutor for B2SlowStreamExecutor {
    async fn run_chat(
        &self,
        req: WebChatRequest,
        events: mpsc::Sender<WebStreamEvent>,
        _approvals: mpsc::Sender<selencode::security::ApprovalRequest>,
    ) {
        let cwd_s = req.cwd.to_string_lossy().to_string();
        let sid = match req.session_id {
            Some(s) if !s.trim().is_empty() => s,
            _ => self
                .store
                .create_session(&cwd_s, "router", "mock-model", "Esai Kopi")
                .unwrap(),
        };
        let _ = self
            .store
            .save_message(&sid, &Message::text(Role::User, &req.message));
        let _ = events
            .send(WebStreamEvent::Start {
                run_id: req.run_id.clone(),
                session_id: sid,
            })
            .await;

        let chunk = "Sejarah kopi bermula dari dataran tinggi Ethiopia pada abad kesembilan. ";
        for _ in 0..20 {
            let _ = events
                .send(WebStreamEvent::Delta {
                    text: chunk.to_string(),
                })
                .await;
        }
        // Tahan run supaya klien sempat menekan tombol Stop (`/cancel`).
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

#[tokio::test]
async fn v0568_frontend_server_api_contract_zero_404s() {
    let dir = temp_dir("contract");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let cfg = test_web_cfg(dir.clone(), Some("contract-secret-token-256"));

    let handle = start_web_server(
        cfg,
        Arc::clone(&store),
        Arc::new(B1ToolMockExecutor {
            store: Arc::clone(&store),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Enumerasi semua referensi `/api/...` literal dari seluruh berkas JS SPA tertanam.
    let re = Regex::new(r#"/api/[A-Za-z0-9_\-/]+"#).unwrap();
    let mut found_routes: BTreeSet<String> = BTreeSet::new();
    for path in ui_assets::embedded_paths() {
        if !path.ends_with(".js") {
            continue;
        }
        if let Some(bytes) = ui_assets::lookup_embedded(&path) {
            let txt = String::from_utf8_lossy(bytes);
            for m in re.find_iter(&txt) {
                let r = m.as_str().trim_end_matches('/').to_string();
                if r != "/api" && r != "/api/runs" && r != "/api/sessions" {
                    found_routes.insert(r);
                }
            }
        }
    }
    found_routes.insert("/api/sessions".into());
    assert!(
        found_routes.contains("/api/auth/me"),
        "bundel SPA harus tetap diperiksa kontraknya atas /api/auth/me"
    );

    // Uji setiap jalur statis di SPA: TIDAK BOLEH ADA SATU PUN YANG 404!
    let post_only = [
        "/api/auth/login",
        "/api/auth/logout",
        "/api/chat/stream",
        "/api/command",
        "/api/sessions/new",
        "/api/uploads",
    ];
    for route in &found_routes {
        let resp = if post_only.contains(&route.as_str()) {
            client
                .post(format!("{base}{route}"))
                .header("CF-Connecting-IP", "198.51.100.10")
                .body("{}")
                .send()
                .await
                .unwrap()
        } else {
            client
                .get(format!("{base}{route}"))
                .header("CF-Connecting-IP", "198.51.100.10")
                .send()
                .await
                .unwrap()
        };
        assert_ne!(
            resp.status().as_u16(),
            404,
            "Kontrak API putus! Jalur {route} yang dirujuk SPA membalas 404!"
        );
    }

    // Khusus `/api/auth/me`: tanpa login -> 401 JSON (non-404!); dengan login -> 200 JSON!
    let me_unauth = client
        .get(format!("{base}/api/auth/me"))
        .header("CF-Connecting-IP", "198.51.100.11")
        .send()
        .await
        .unwrap();
    assert_eq!(me_unauth.status().as_u16(), 401);
    let me_body: Value = me_unauth.json().await.unwrap();
    assert_eq!(me_body["authenticated"], false);
    assert_eq!(me_body["configured"], true);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v0568_standalone_login_s1_revocable_sessions_s2_ratelimit_s3_s4_s6() {
    let dir = temp_dir("sec");
    let db_path = dir.join("selen.db");
    let store = Arc::new(Store::open_at(&db_path).unwrap());
    let cfg = test_web_cfg(dir.clone(), Some("token-lama-produksi-123"));

    let handle = start_web_server(
        cfg.clone(),
        Arc::clone(&store),
        Arc::new(B1ToolMockExecutor {
            store: Arc::clone(&store),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Halaman `/login` mandiri: 200 OK, Moonlit, tidak memuat bundel SPA nodes/2, header keamanan S4 lengkap.
    let login_page = client
        .get(format!("{base}/login"))
        .header("CF-Connecting-IP", "203.0.113.5")
        .send()
        .await
        .unwrap();
    assert_eq!(login_page.status().as_u16(), 200);
    let hdrs = login_page.headers().clone();
    assert_eq!(
        hdrs.get("x-frame-options").and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert!(hdrs
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("frame-ancestors 'none'"));
    assert!(hdrs.contains_key("strict-transport-security"));
    assert_eq!(
        hdrs.get("x-content-type-options").and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let html = login_page.text().await.unwrap();
    assert!(html.contains("selen-token-input") && html.contains("Masuk") && html.contains("#0C0D10"));
    assert!(!html.contains("/_app/immutable/nodes/2"));

    // 2. S1 + S3: login valid -> cookie ID sesi acak (!= token master), Secure, HttpOnly, Max-Age=604800.
    let login_res = client
        .post(format!("{base}/api/auth/login"))
        .header("CF-Connecting-IP", "203.0.113.5")
        .json(&json!({"token": "token-lama-produksi-123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login_res.status().as_u16(), 200);
    let set_cookie = login_res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.starts_with("selen_auth="));
    assert!(!set_cookie.contains("token-lama-produksi-123"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Max-Age=604800"));
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

    // S1: mengirim token master mentah sebagai cookie WAJIB ditolak 401!
    let raw_tok_cookie = client
        .get(format!("{base}/api/status"))
        .header("CF-Connecting-IP", "203.0.113.5")
        .header("Cookie", "selen_auth=token-lama-produksi-123")
        .send()
        .await
        .unwrap();
    assert_eq!(raw_tok_cookie.status().as_u16(), 401);

    // Cookie sesi acak sah -> /api/auth/me 200 & /api/status 200.
    assert_eq!(
        client
            .get(format!("{base}/api/auth/me"))
            .header("CF-Connecting-IP", "203.0.113.5")
            .header("Cookie", &cookie_pair)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    // S1: logout mencabut sesi di server -> replay cookie lama WAJIB ditolak 401!
    let logout_res = client
        .post(format!("{base}/api/auth/logout"))
        .header("CF-Connecting-IP", "203.0.113.5")
        .header("Cookie", &cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_res.status().as_u16(), 200);

    let replay_after_logout = client
        .get(format!("{base}/api/status"))
        .header("CF-Connecting-IP", "203.0.113.5")
        .header("Cookie", &cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay_after_logout.status().as_u16(),
        401,
        "S1: cookie lama sesudah logout WAJIB ditolak di server!"
    );

    // 3. S2: 20 tebakan login salah dengan X-Forwarded-For berganti-ganti WAJIB tetap kena 429!
    let mut saw_429 = false;
    for i in 1..=20 {
        let r = client
            .post(format!("{base}/api/auth/login"))
            .header("Host", "selen.ryukomik.com")
            .header("X-Forwarded-For", format!("198.51.100.{i}"))
            .json(&json!({"token": format!("tebak-salah-{i}")}))
            .send()
            .await
            .unwrap();
        if r.status().as_u16() == 429 {
            saw_429 = true;
            break;
        }
    }
    assert!(
        saw_429,
        "S2: memutar X-Forwarded-For TIDAK boleh bisa menghindari rate limiter login!"
    );

    // S2: tebak Bearer token salah berulang pada IP tepercaya baru -> juga kena 429!
    let mut bearer_429 = false;
    for i in 1..=12 {
        let r = client
            .get(format!("{base}/api/status"))
            .header("CF-Connecting-IP", "198.51.100.200")
            .header("Authorization", format!("Bearer salah-{i}"))
            .send()
            .await
            .unwrap();
        if r.status().as_u16() == 429 {
            bearer_429 = true;
            break;
        }
    }
    assert!(
        bearer_429,
        "S2: percobaan Bearer salah berulang WAJIB kena 429 RATE_LIMITED!"
    );

    // 4. S6: body JSON > 2 MiB ke rute non-upload membalas 413 Payload Too Large rapi (bukan reset TCP).
    {
        let mut sock = TcpStream::connect(handle.addr).await.unwrap();
        let req = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 3145728\r\n\r\n";
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp_str.starts_with("HTTP/1.1 413"),
            "S6: body > 2 MiB harus dibalas HTTP 413 rapi, dapat: {resp_str}"
        );
    }

    // 5. S1 Rotasi token: login sesi baru, restart server dengan token baru -> cookie lama ditolak 401!
    let login2 = client
        .post(format!("{base}/api/auth/login"))
        .header("CF-Connecting-IP", "203.0.113.99")
        .json(&json!({"token": "token-lama-produksi-123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login2.status().as_u16(), 200);
    let old_cookie2 = login2
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    handle.shutdown().await;

    let mut cfg_rot = cfg;
    cfg_rot.auth_token = Some("token-baru-rotasi-999".into());
    let handle2 = start_web_server(
        cfg_rot,
        Arc::clone(&store),
        Arc::new(B1ToolMockExecutor {
            store: Arc::clone(&store),
        }),
    )
    .await
    .unwrap();
    let base2 = format!("http://{}", handle2.addr);
    let after_rot = client
        .get(format!("{base2}/api/status"))
        .header("CF-Connecting-IP", "203.0.113.99")
        .header("Cookie", &old_cookie2)
        .send()
        .await
        .unwrap();
    assert_eq!(
        after_rot.status().as_u16(),
        401,
        "S1: sesudah rotasi token web, seluruh sesi cookie lama WAJIB ditolak!"
    );

    handle2.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v0568_b1_trace_zero_orphan_running_history_and_inline_selena_improvement() {
    let dir = temp_dir("b1");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let cfg = test_web_cfg(dir.clone(), None);
    let handle = start_web_server(
        cfg,
        Arc::clone(&store),
        Arc::new(B1ToolMockExecutor {
            store: Arc::clone(&store),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    let res = client
        .post(format!("{base}/api/chat/stream"))
        .json(&json!({"message": "Buat halo.txt lalu cat halo.txt", "autoApprove": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body = res.text().await.unwrap();

    // Parse seluruh frame SSE `data: {...}`
    let mut running_ids: Vec<(String, String)> = Vec::new();
    let mut final_events: Vec<Value> = Vec::new();
    let mut done_payload: Option<Value> = None;
    for line in body.lines() {
        if let Some(raw) = line.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                match v.get("type").and_then(|t| t.as_str()) {
                    Some("tool_event") => {
                        let ev = v["event"].clone();
                        if ev["status"] == "running" {
                            running_ids.push((
                                ev["id"].as_str().unwrap().to_string(),
                                ev["name"].as_str().unwrap().to_string(),
                            ));
                        } else {
                            final_events.push(ev);
                        }
                    }
                    Some("done") => done_payload = Some(v),
                    _ => {}
                }
            }
        }
    }

    let done = done_payload.expect("stream harus berakhir dengan frame done");
    let tools = done["assistantMessage"]["toolEvents"]
        .as_array()
        .expect("assistantMessage.toolEvents harus ada");
    assert_eq!(
        tools.len(),
        4,
        "B1: 4 tool harus menjadi tepat 4 entri (bukan 8 entri ganda Berjalan+Selesai!): {tools:?}"
    );
    assert!(
        tools.iter().all(|t| t["status"] != "running"),
        "B1: NOL entri berstatus running tersisa saat giliran selesai: {tools:?}"
    );
    // Setiap ID `running` harus cocok dengan ID event akhirnya!
    for (rid, _) in &running_ids {
        assert!(
            final_events.iter().any(|e| e["id"].as_str() == Some(rid.as_str())),
            "B1: event running {rid} wajib ditutup memakai ID yang sama!"
        );
    }

    // Verifikasi detail sesi riwayat: historical toolEvents hadir & Selena improvement menempel di pesan pemicu (top-level kosong!).
    let sid = done["dbSessionId"].as_str().unwrap();
    let detail: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sess = &detail["session"];
    assert!(
        sess["improvements"].as_array().unwrap().is_empty(),
        "Selena improvement tidak boleh mengambang di session.improvements top-level"
    );
    let msgs = sess["messages"].as_array().unwrap();
    let last_asst = msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .expect("pesan asisten harus ada");
    assert!(
        !last_asst["improvements"].as_array().unwrap().is_empty(),
        "Selena improvement wajib menempel tepat di bawah pesan asisten pemicunya!"
    );
    assert!(
        !last_asst["toolEvents"].as_array().unwrap().is_empty(),
        "B1 riwayat: toolEvents historis wajib terbaca saat membuka sesi lama!"
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v0568_b2_stop_preserves_partial_in_db_and_b2b_keeps_session_id() {
    let dir = temp_dir("b2");
    let store = Arc::new(Store::open_at(&dir.join("selen.db")).unwrap());
    let cfg = test_web_cfg(dir.clone(), None);
    let handle = start_web_server(
        cfg,
        Arc::clone(&store),
        Arc::new(B2SlowStreamExecutor {
            store: Arc::clone(&store),
        }),
    )
    .await
    .unwrap();
    let base = format!("http://{}", handle.addr);
    let client = reqwest::Client::new();

    // Mulai streaming di task latar agar kita bisa menekan `/cancel` di tengah jalan.
    let base_bg = base.clone();
    let stream_task = tokio::spawn(async move {
        let c = reqwest::Client::new();
        let _ = c
            .post(format!("{base_bg}/api/chat/stream"))
            .json(&json!({"message": "Tulis esai panjang tentang sejarah kopi", "autoApprove": true}))
            .send()
            .await;
    });

    // Tunggu sampai run aktif & teks parsial sudah terakumulasi.
    let mut run_id = String::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let act: Value = client
            .get(format!("{base}/api/runs/active"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(first) = act["runs"].as_array().and_then(|a| a.first()) {
            if first["textLength"].as_u64().unwrap_or(0) >= 1000 {
                run_id = first["runId"].as_str().unwrap().to_string();
                break;
            }
        }
    }
    assert!(
        !run_id.is_empty(),
        "run aktif dengan parsial >= 1000 char harus terdeteksi"
    );

    // Tekan Stop (`/api/runs/:id/cancel`)!
    let cancel_res: Value = client
        .post(format!("{base}/api/runs/{run_id}/cancel"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel_res["cancelled"], true);
    let sid = cancel_res["dbSessionId"]
        .as_str()
        .expect("B2b: respons cancel wajib mengembalikan dbSessionId agar klien tidak membelah sesi");
    let partial_resp = cancel_res["assistantMessage"]["content"]
        .as_str()
        .expect("B2: respons cancel wajib mengembalikan assistantMessage parsial");
    assert!(partial_resp.contains("Sejarah kopi bermula"));
    assert!(partial_resp.contains("[Dibatalkan oleh pengguna]"));

    // Muat ulang riwayat sesi dari DB -> pesan parsial + penanda pembatalan WAJIB ada di SQLite!
    let detail: Value = client
        .get(format!("{base}/api/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msgs = detail["session"]["messages"].as_array().unwrap();
    let saved_asst = msgs
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("B2: pesan parsial assistant wajib tersimpan di DB sesudah Stop!");
    let saved_txt = saved_asst["content"].as_str().unwrap();
    assert!(saved_txt.len() >= 1000);
    assert!(saved_txt.contains("Sejarah kopi bermula"));
    assert!(saved_txt.contains("[Dibatalkan oleh pengguna]"));

    stream_task.abort();
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v0568_human_readable_provider_error_hides_raw_upstream_json() {
    let raw = r#"404 Not Found: {"error":{"message":"No active credentials for provider: antigravity","type":"invalid_request_error","code":"model_not_found"}}"#;
    let (human, detail) = format_human_provider_error(raw);
    assert!(!human.contains("{\"error\""));
    assert!(human.contains("No active credentials for provider: antigravity"));
    assert!(human.contains("Pilih model lain"));
    assert_eq!(detail.as_deref(), Some(raw));

    // Pesan biasa (bukan JSON upstream) tidak diubah.
    let (plain, plain_detail) = format_human_provider_error("Dibatalkan oleh pengguna.");
    assert_eq!(plain, "Dibatalkan oleh pengguna.");
    assert!(plain_detail.is_none());
}
