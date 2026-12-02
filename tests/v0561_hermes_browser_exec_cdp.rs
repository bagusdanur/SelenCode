//! Uji regresi & penerimaan v0.5.61 — Lightweight Zero-Dep Chromium CDP `browser_exec` (adaptasi Hermes):
//! 1. Guard URL SSRF (`validate_browser_url`): izinkan http/https & localhost/127.0.0.1, tolak keras
//!    `file://`, `javascript:`, metadata cloud `169.254.169.254`, IP privat LAN `10.0.0.1`.
//! 2. Dekoder Base64 murni (`decode_base64`): round-trip PNG + tolak payload korup.
//! 3. End-to-end mock CDP WebSocket server (RFC-6455 nyata di `127.0.0.1:0`): uji batch `goto`, `fill`,
//!    `click`, `press`, `snapshot`, `extract_text`, `screenshot` (menulis PNG nyata di sandbox),
//!    redaksi secret, dan penutupan sesi bersih (`keep_session=false`).
//! 4. Progressive disclosure toolset `browser`: 0 token di prompt biasa (`< 2.000` token awal),
//!    aktif otomatis pada prompt interaksi browser, serta diblokir di `is_status_query_blocked_tool`.

use selencode::agent::context::{analyze_token_breakdown, build_system_prompt};
use selencode::agent::is_status_query_blocked_tool;
use selencode::agent::plan::TurnMode;
use selencode::providers::{encode_base64, Message, Role};
use selencode::tools::browser::{decode_base64, validate_browser_url, BrowserExec};
use selencode::tools::toolsets::{
    active_tool_specs_for_turn, select_initial_toolsets, select_resume_initial_toolsets,
};
use selencode::tools::{default_registry, Ctx, Tool};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selencode_v0561_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Tulis satu frame text WebSocket tak-bermask dari server mock -> klien (RFC-6455).
async fn write_server_ws_text(stream: &mut tokio::net::TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x81); // FIN=1, opcode=text
    if payload.len() <= 125 {
        frame.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

/// Baca satu frame bermask dari klien -> server mock (RFC-6455).
async fn read_client_ws_text(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut head = [0u8; 2];
    if stream.read_exact(&mut head).await.is_err() {
        return None;
    }
    let opcode = head[0] & 0x0f;
    if opcode == 0x8 {
        return None;
    }
    let masked = (head[1] & 0x80) != 0;
    let len7 = (head[1] & 0x7f) as usize;
    let payload_len = match len7 {
        0..=125 => len7,
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.ok()?;
            u16::from_be_bytes(ext) as usize
        }
        _ => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.ok()?;
            u64::from_be_bytes(ext) as usize
        }
    };
    let mask = if masked {
        let mut mk = [0u8; 4];
        stream.read_exact(&mut mk).await.ok()?;
        Some(mk)
    } else {
        None
    };
    let mut buf = vec![0u8; payload_len];
    if payload_len > 0 {
        stream.read_exact(&mut buf).await.ok()?;
    }
    if let Some(mk) = mask {
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= mk[i & 3];
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[tokio::test]
async fn v0561_browser_url_ssrf_guard_and_base64_roundtrip() {
    // Localhost diizinkan untuk uji dev server lokal
    assert!(validate_browser_url("http://127.0.0.1:4320/login").await.is_ok());
    assert!(validate_browser_url("http://localhost:3000").await.is_ok());

    // Skema berbahaya & IP SSRF/metadata cloud wajib ditolak keras!
    assert!(validate_browser_url("file:///etc/passwd").await.is_err());
    assert!(validate_browser_url("javascript:alert(1)").await.is_err());
    assert!(validate_browser_url("chrome://settings").await.is_err());
    assert!(validate_browser_url("http://169.254.169.254/latest/meta-data/").await.is_err());
    assert!(validate_browser_url("http://10.0.0.1/admin").await.is_err());
    assert!(validate_browser_url("http://192.168.1.1/").await.is_err());

    // Round-trip base64 PNG header
    let sample_png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01];
    let enc = encode_base64(sample_png);
    let dec = decode_base64(&enc).expect("decode_base64 wajib lulus");
    assert_eq!(dec, sample_png);
    assert!(decode_base64("not-valid!").is_err());
}

#[tokio::test]
async fn v0561_browser_exec_batch_actions_over_real_rfc6455_cdp_ws() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_methods.clone();

    // Header PNG 1x1 valid kecil untuk mock `Page.captureScreenshot`
    let fake_png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xde, 0xad];
    let fake_png_b64 = encode_base64(&fake_png);

    let server_handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        // Baca HTTP Upgrade request hingga `\r\n\r\n`
        let mut req_buf = Vec::new();
        let mut b = [0u8; 1];
        while !req_buf.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut b).await.unwrap();
            req_buf.push(b[0]);
        }
        let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy\r\n\r\n";
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        while let Some(raw) = read_client_ws_text(&mut stream).await {
            let v: Value = serde_json::from_str(&raw).unwrap();
            let id = v["id"].as_u64().unwrap();
            let method = v["method"].as_str().unwrap().to_string();
            seen_clone.lock().unwrap().push(method.clone());

            let result = match method.as_str() {
                "Page.enable" | "Runtime.enable" | "Input.dispatchKeyEvent" => json!({}),
                "Page.navigate" => json!({ "frameId": "F1" }),
                "Page.captureScreenshot" => json!({ "data": fake_png_b64 }),
                "Runtime.evaluate" => {
                    let expr = v["params"]["expression"].as_str().unwrap_or("");
                    if expr.contains("Elemen interaktif") {
                        json!({ "result": { "value": "Title: Selen Demo App\nURL: http://127.0.0.1:4320/\nElemen interaktif (2):\n[1] <input:text> sel=\"#q\" \"Cari...\"\n[2] <button> sel=\"#go\" \"Submit\"" } })
                    } else if expr.contains("document.readyState") {
                        json!({ "result": { "value": "complete" } })
                    } else if expr.contains("document.title || ''") {
                        json!({ "result": { "value": "Selen Demo App" } })
                    } else if expr.contains("el.click()") {
                        json!({ "result": { "value": "OK: klik button \"Submit\"" } })
                    } else if expr.contains("setter.call") {
                        json!({ "result": { "value": "OK: isi #q" } })
                    } else {
                        // Sertakan secret sintetis untuk menguji redaksi otomatis output browser_exec!
                        json!({ "result": { "value": "Hasil pencarian SelenCode OK (sk-proj-secret1234567890abcdef123456)" } })
                    }
                }
                _ => json!({}),
            };
            let reply = json!({ "id": id, "result": result }).to_string();
            write_server_ws_text(&mut stream, &reply).await;
        }
    });

    let dir = temp_dir("cdp-batch");
    let ctx = Ctx::new(dir.clone(), true);
    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/1", addr.port());

    let out = BrowserExec
        .run(
            json!({
                "url": "http://127.0.0.1:4320/",
                "cdp_url": ws_url,
                "keep_session": false,
                "actions": [
                    {"op": "fill", "selector": "#q", "value": "selencode"},
                    {"op": "click", "selector": "#go"},
                    {"op": "press", "key": "Enter"},
                    {"op": "snapshot", "max_elements": 10},
                    {"op": "extract_text", "selector": "main", "max_chars": 1000},
                    {"op": "screenshot", "path": ".selencode/previews/test_shot.png"}
                ]
            }),
            &ctx,
        )
        .await
        .expect("batch browser_exec atas mock CDP WS wajib sukses");

    assert!(out.contains("Selen Demo App"), "hasil goto wajib memuat title: {out}");
    assert!(out.contains("OK: isi #q"), "hasil fill wajib tercatat: {out}");
    assert!(out.contains("OK: klik button"), "hasil click wajib tercatat: {out}");
    assert!(out.contains("press: Enter"), "hasil press wajib tercatat: {out}");
    assert!(out.contains("Elemen interaktif (2)"), "hasil snapshot wajib ringkas: {out}");
    assert!(
        out.contains("Hasil pencarian SelenCode OK")
            && !out.contains("sk-proj-secret1234567890abcdef123456"),
        "secret pada teks halaman wajib diredaksi otomatis: {out}"
    );
    assert!(out.contains("screenshot tersimpan"), "screenshot wajib tersimpan: {out}");

    let saved_png = std::fs::read(dir.join(".selencode/previews/test_shot.png"))
        .expect("file PNG screenshot wajib ada di sandbox");
    assert_eq!(saved_png, fake_png);

    let methods = seen_methods.lock().unwrap().clone();
    assert!(methods.iter().any(|m| m == "Page.navigate"));
    assert!(methods.iter().any(|m| m == "Input.dispatchKeyEvent"));
    assert!(methods.iter().any(|m| m == "Page.captureScreenshot"));

    server_handle.abort();
}

#[test]
fn v0561_browser_toolset_is_on_demand_status_blocked_and_zero_overhead_on_normal_prompt() {
    let dir = temp_dir("toolset-budget");
    let reg = default_registry();
    assert!(
        reg.get("browser_exec").is_some(),
        "browser_exec wajib terdaftar di default_registry"
    );
    assert!(
        is_status_query_blocked_tool("browser_exec"),
        "browser_exec wajib diblokir pada pertanyaan status murni ('Sampai mana?')"
    );

    // Prompt biasa: toolset `browser` TIDAK aktif -> 0 token overhead, prompt awal < 2.000 token!
    let normal_ts = select_initial_toolsets(
        "buat file hello.txt berisi Halo",
        &dir,
        false,
        TurnMode::Execute,
    );
    assert!(!normal_ts.contains("browser"));
    let specs = active_tool_specs_for_turn(
        &reg,
        &normal_ts,
        &HashSet::new(),
        TurnMode::Execute,
        false,
    );
    let sys = build_system_prompt(&dir, &specs);
    let msgs = vec![
        Message::text(Role::System, sys),
        Message::text(Role::User, "buat file hello.txt berisi Halo"),
    ];
    let bd = analyze_token_breakdown(&msgs, &specs, reg.names().len());
    assert!(
        bd.total_tokens() < 2_000,
        "prompt awal wajib tetap < 2.000 token, dapat {}",
        bd.total_tokens()
    );

    // Prompt interaksi browser: toolset `browser` otomatis aktif di Call #1 (baik sesi baru maupun resume)!
    let browser_ts = select_initial_toolsets(
        "buka di browser https://example.com lalu klik tombol login",
        &dir,
        false,
        TurnMode::Execute,
    );
    assert!(browser_ts.contains("browser"));

    let resume_browser_ts = select_resume_initial_toolsets(
        "isi form di browser sekarang",
        &dir,
        false,
        TurnMode::Execute,
    );
    assert!(resume_browser_ts.contains("browser"));
}
