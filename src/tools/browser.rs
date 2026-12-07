//! Lightweight Headless Browser Automation Tool (`browser_exec`, v0.5.61 — adaptasi Hermes).
//!
//! Mengemudikan Chromium/Chrome/Edge secara langsung lewat Chrome DevTools Protocol (CDP)
//! menggunakan klien WebSocket RFC-6455 murni berbasis `tokio::net::TcpStream` (**0 crate tambahan**,
//! **0 unduhan Playwright 300 MB**, **0 dependensi Node/Python**).
//!
//! Filosofi hemat token ala Hermes `browser_exec`:
//! - 1 tool tunggal on-demand di toolset `browser` (`0 token` saat tidak dipakai).
//! - Eksekusi batch `actions[]` dalam 1 panggilan LLM (`goto`, `wait`, `snapshot`, `click`, `fill`,
//!   `press`, `select`, `scroll`, `extract_text`, `extract_links`, `screenshot`, `eval`, `close`).
//! - Snapshot interaktif ringkas (bukan dump 50 KB HTML mentah) + redaksi secret + pagu output ketat.
//! - Sesi tab/cookie tetap hidup antar panggilan dalam 1 sesi & otomatis ditutup saat idle > 3 menit
//!   atau saat `BrowserSessionManager` di-drop (anti Chromium zombie).
//! - Mendukung 3 mode otomatis: `SELEN_BROWSER_CDP_URL` (sambung ke Chrome/Chromium aktif atau VPS
//!   untuk pengguna Termux), auto-launch headless Chromium lokal, atau fallback jelas ke `fetch_url`.

use super::{schema, str_arg, Ctx, Tool};
use crate::providers::{encode_base64, ToolSpec};
use crate::security::{is_secret_file, redact_secrets, resolve_in_sandbox};
use crate::tools::visual_preview::detect_preview_capabilities;
use crate::tools::web::check_url_allowed;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const IDLE_TIMEOUT_SECS: u64 = 180;
const CDP_CALL_TIMEOUT_SECS: u64 = 25;
const MAX_WS_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_BATCH_ACTIONS: usize = 20;
const MAX_EXTRACT_CHARS: usize = 6_000;
const MAX_EVAL_CHARS: usize = 3_000;
const MAX_TOTAL_OUTPUT_CHARS: usize = 8_000;
const DEFAULT_VIEWPORT_W: u32 = 1280;
const DEFAULT_VIEWPORT_H: u32 = 800;
const MOBILE_VIEWPORT_W: u32 = 390;
const MOBILE_VIEWPORT_H: u32 = 844;

/// Penanda baku harness bahwa verifikasi UI telah lolos pemeriksaan jangkauan nyata
/// (elemen ada + terlihat + bebas tutupan lewat `elementFromPoint` + ketukan koordinat CDP nyata, `v0.5.78`).
pub const UI_REACHABILITY_VERIFIED_MARKER: &str = "[UI_REACHABILITY_VERIFIED]";
/// Penanda baku harness bahwa pemeriksaan jangkauan UI menemukan elemen tersembunyi/tertutup/tak terjangkau (`v0.5.78`).
pub const UI_REACHABILITY_FAILED_MARKER: &str = "[UI_REACHABILITY_FAILED]";
/// Penanda bahwa aksi klik dilakukan lewat JS langsung (`el.click()`), bukan ketukan koordinat nyata (`v0.5.78`).
pub const BLIND_JS_CLICK_MARKER: &str = "[BLIND_JS_CLICK]";
/// Batas keras tangkapan layar tinjau visual per giliran untuk tugas frontend (`v0.5.78` Brief 4.3: maks 2).
pub const MAX_VISUAL_REVIEW_SCREENSHOTS: usize = 2;

/// Cek cepat berbasis fakta mesin (bukan tebakan kata): apakah browser CDP siap dipakai
/// (`SELEN_BROWSER_CDP_URL` terisi oleh pemilik atau biner Chromium/Chrome/Edge tersedia di host).
/// Dipakai `inactive_toolsets_hint` agar Termux tanpa Chromium tidak memicu `activate_toolset(["browser"])`
/// yang memutasi `tools[]` & memecah prompt cache puluhan ribu token hanya untuk langsung error (v0.5.62).
pub fn browser_is_available() -> bool {
    let has_cdp_env = std::env::var("SELEN_BROWSER_CDP_URL")
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    has_cdp_env || detect_preview_capabilities().browser_bin.is_some()
}

/// Validasi URL target browser: hanya `http://`/`https://`.
/// `localhost`/`127.0.0.1`/`[::1]` diizinkan untuk menguji dev server lokal,
/// sedangkan semua host non-localhost wajib lolos cek SSRF `check_url_allowed`
/// (memblokir metadata cloud `169.254.169.254`, IP privat LAN, DNS rebinding, `file://`, dll.).
pub async fn validate_browser_url(raw: &str) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("URL tidak boleh kosong"));
    }
    let url = reqwest::Url::parse(trimmed).map_err(|e| anyhow!("URL tidak valid: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(anyhow!(
                "skema '{other}' ditolak pada browser_exec: hanya http/https yang diizinkan"
            ));
        }
    }
    let host_low = url
        .host_str()
        .ok_or_else(|| anyhow!("URL tanpa host"))?
        .to_ascii_lowercase();
    if matches!(
        host_low.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    ) {
        return Ok(url);
    }
    check_url_allowed(trimmed).await
}

/// Dekoder Base64 standar murni Rust (untuk menyimpan PNG dari CDP `Page.captureScreenshot`
/// tanpa menambah crate eksternal).
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.len() % 4 != 0 {
        return Err(anyhow!("panjang payload base64 tidak valid"));
    }
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    for chunk in cleaned.chunks_exact(4) {
        let a = val(chunk[0]).ok_or_else(|| anyhow!("karakter base64 tidak valid"))?;
        let b = val(chunk[1]).ok_or_else(|| anyhow!("karakter base64 tidak valid"))?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| anyhow!("karakter base64 tidak valid"))?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).ok_or_else(|| anyhow!("karakter base64 tidak valid"))?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut cut: String = s.chars().take(max_chars).collect();
    cut.push_str("\n… [dipotong batas token browser_exec]");
    cut
}

/// Klien WebSocket RFC-6455 minimalis khusus komunikasi JSON-RPC Chrome DevTools Protocol (CDP).
pub struct CdpWsClient {
    stream: TcpStream,
    next_id: u64,
}

impl CdpWsClient {
    /// Buka koneksi WebSocket `ws://host:port/path` ke endpoint CDP browser.
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let url = reqwest::Url::parse(ws_url)
            .map_err(|e| anyhow!("URL WebSocket CDP tidak valid '{ws_url}': {e}"))?;
        if url.scheme() != "ws" {
            return Err(anyhow!(
                "hanya ws:// yang didukung untuk koneksi CDP lokal (dapat: {})",
                url.scheme()
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("URL CDP tanpa host"))?
            .to_string();
        let port = url.port_or_known_default().unwrap_or(80);
        let mut path = url.path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(q) = url.query() {
            path.push('?');
            path.push_str(q);
        }

        let mut stream = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| anyhow!("timeout koneksi TCP ke CDP {host}:{port}"))??;

        let nonce = uuid::Uuid::new_v4();
        let ws_key = encode_base64(nonce.as_bytes());
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host}:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        // Baca header respons HTTP hingga `\r\n\r\n`
        let mut hdr_buf: Vec<u8> = Vec::with_capacity(512);
        let mut b = [0u8; 1];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if Instant::now() > deadline {
                return Err(anyhow!("timeout handshake WebSocket CDP"));
            }
            if hdr_buf.len() > 16 * 1024 {
                return Err(anyhow!("header handshake CDP terlalu besar"));
            }
            stream.read_exact(&mut b).await?;
            hdr_buf.push(b[0]);
            if hdr_buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let hdr_text = String::from_utf8_lossy(&hdr_buf);
        let status_line = hdr_text.lines().next().unwrap_or("");
        if !status_line.contains(" 101 ") {
            return Err(anyhow!(
                "handshake WebSocket CDP gagal (bukan 101 Switching Protocols): {status_line}"
            ));
        }

        Ok(Self { stream, next_id: 0 })
    }

    async fn write_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let len = payload.len();
        let mut frame = Vec::with_capacity(len + 14);
        frame.push(0x80 | (opcode & 0x0f));
        if len <= 125 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask_uuid = uuid::Uuid::new_v4();
        let mask = &mask_uuid.as_bytes()[..4];
        frame.extend_from_slice(mask);
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn read_text_message(&mut self) -> Result<String> {
        let mut assembled: Vec<u8> = Vec::new();
        loop {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head).await?;
            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let len7 = (head[1] & 0x7f) as u64;
            let payload_len: usize = match len7 {
                0..=125 => len7 as usize,
                126 => {
                    let mut ext = [0u8; 2];
                    self.stream.read_exact(&mut ext).await?;
                    u16::from_be_bytes(ext) as usize
                }
                127 => {
                    let mut ext = [0u8; 8];
                    self.stream.read_exact(&mut ext).await?;
                    let v = u64::from_be_bytes(ext);
                    if v > MAX_WS_FRAME_BYTES as u64 {
                        return Err(anyhow!("frame WebSocket CDP melebihi batas 32 MB"));
                    }
                    v as usize
                }
                _ => unreachable!(),
            };
            if payload_len > MAX_WS_FRAME_BYTES {
                return Err(anyhow!("frame WebSocket CDP melebihi batas 32 MB"));
            }
            let mask_key = if masked {
                let mut mk = [0u8; 4];
                self.stream.read_exact(&mut mk).await?;
                Some(mk)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                self.stream.read_exact(&mut payload).await?;
            }
            if let Some(mk) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mk[i & 3];
                }
            }
            match opcode {
                0x8 => return Err(anyhow!("koneksi CDP WebSocket ditutup oleh browser")),
                0x9 => {
                    // Ping -> segera balas Pong bermask sesuai RFC-6455
                    let _ = self.write_masked_frame(0xA, &payload).await;
                }
                0xA => {} // Pong -> abaikan
                0x1 | 0x0 => {
                    if assembled.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        return Err(anyhow!("pesan WebSocket CDP melebihi batas 32 MB"));
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return Ok(String::from_utf8_lossy(&assembled).into_owned());
                    }
                }
                _ => {}
            }
        }
    }

    /// Kirim panggilan RPC CDP dan tunggu respons dengan `id` yang cocok.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let raw = serde_json::to_string(&req)?;
        self.write_masked_frame(0x1, raw.as_bytes()).await?;

        let fut = async {
            loop {
                let msg = self.read_text_message().await?;
                let parsed: Value = match serde_json::from_str(&msg) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if parsed.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    if let Some(err) = parsed.get("error") {
                        let emsg = err
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("CDP error");
                        return Err(anyhow!("CDP {method} gagal: {emsg}"));
                    }
                    return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(CDP_CALL_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| anyhow!("timeout CDP pada metode '{method}' ({CDP_CALL_TIMEOUT_SECS}s)"))?
    }

    /// Evaluasi ekspresi JS di halaman aktif (`Runtime.evaluate`, `awaitPromise=true`, `returnByValue=true`).
    pub async fn eval_js(&mut self, expression: &str) -> Result<Value> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let detail = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("JavaScript exception");
            return Err(anyhow!("JS error: {detail}"));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}

struct ActiveBrowser {
    child: Option<Child>,
    user_data_dir: Option<PathBuf>,
    ws: CdpWsClient,
    last_used: Instant,
}

impl Drop for ActiveBrowser {
    fn drop(&mut self) {
        if let Some(ref mut ch) = self.child {
            let _ = ch.start_kill();
        }
        if let Some(ref dir) = self.user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Manajer sesi Chromium headless/CDP per sesi SelenCode.
/// Menjaga tab/cookie tetap hidup antar panggilan dan otomatis membersihkan proses Chromium
/// saat idle > 3 menit atau saat sesi selesai (0 zombie RAM).
pub struct BrowserSessionManager {
    inner: Mutex<Option<ActiveBrowser>>,
}

impl Default for BrowserSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserSessionManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub async fn close(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(mut active) = guard.take() {
            if let Some(ref mut ch) = active.child {
                let _ = ch.kill().await;
                let _ = ch.wait().await;
            }
            if let Some(ref dir) = active.user_data_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    async fn resolve_ws_url_from_http(base_http: &str) -> Result<String> {
        let base = base_http.trim_end_matches('/');
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .build()?;
        let list_url = format!("{base}/json/list");
        let targets: Value = client.get(&list_url).send().await?.json().await?;
        if let Some(arr) = targets.as_array() {
            if let Some(ws) = arr.iter().find_map(|t| {
                let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
                if is_page {
                    t.get("webSocketDebuggerUrl")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                } else {
                    None
                }
            }) {
                return Ok(ws);
            }
        }
        // Buat tab kosong bila belum ada target `page`
        let new_url = format!("{base}/json/new?about:blank");
        let created: Value = match client.put(&new_url).send().await {
            Ok(r) if r.status().is_success() => r.json().await?,
            _ => client.get(&new_url).send().await?.json().await?,
        };
        created
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("endpoint CDP {base} tidak mengembalikan webSocketDebuggerUrl"))
    }

    async fn connect_external(cdp_url: &str) -> Result<ActiveBrowser> {
        let trimmed = cdp_url.trim();
        let ws_url = if trimmed.starts_with("ws://") {
            trimmed.to_string()
        } else if trimmed.starts_with("http://") {
            Self::resolve_ws_url_from_http(trimmed).await?
        } else {
            return Err(anyhow!(
                "SELEN_BROWSER_CDP_URL / cdp_url harus diawali http:// atau ws:// (dapat: '{trimmed}')"
            ));
        };
        let mut ws = CdpWsClient::connect(&ws_url).await?;
        let _ = ws.call("Page.enable", json!({})).await;
        let _ = ws.call("Runtime.enable", json!({})).await;
        Ok(ActiveBrowser {
            child: None,
            user_data_dir: None,
            ws,
            last_used: Instant::now(),
        })
    }

    async fn launch_local_headless() -> Result<ActiveBrowser> {
        let caps = detect_preview_capabilities();
        let Some(bin) = caps.browser_bin else {
            return Err(anyhow!(
                "Chromium/Chrome/Edge tidak ditemukan di mesin ini. \
                 Untuk membaca halaman statis pakai `fetch_url`; di Linux/Termux pasang Chromium \
                 (`pkg install tur-repo && pkg install chromium` atau `apt install chromium`), \
                 atau arahkan ke browser VPS/PC via env `SELEN_BROWSER_CDP_URL=http://127.0.0.1:9222`."
            ));
        };
        // Pilih port lokal bebas
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);

        let user_data_dir = std::env::temp_dir().join(format!(
            "selen_cdp_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&user_data_dir)?;

        let mut cmd = Command::new(&bin);
        cmd.args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--mute-audio",
            "--no-first-run",
            "--no-default-browser-check",
            &format!("--window-size={DEFAULT_VIEWPORT_W},{DEFAULT_VIEWPORT_H}"),
            "--remote-debugging-address=127.0.0.1",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", user_data_dir.display()),
            "about:blank",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("gagal meluncurkan Chromium ({}): {e}", bin.display()))?;

        let http_base = format!("http://127.0.0.1:{port}");
        let mut ws_url_opt = None;
        for _ in 0..80 {
            if let Ok(Some(status)) = child.try_wait() {
                let _ = std::fs::remove_dir_all(&user_data_dir);
                return Err(anyhow!(
                    "Chromium langsung berhenti sebelum CDP siap (exit: {status})"
                ));
            }
            if let Ok(ws_url) = Self::resolve_ws_url_from_http(&http_base).await {
                ws_url_opt = Some(ws_url);
                break;
            }
            tokio::time::sleep(Duration::from_millis(125)).await;
        }
        let Some(ws_url) = ws_url_opt else {
            let _ = child.kill().await;
            let _ = std::fs::remove_dir_all(&user_data_dir);
            return Err(anyhow!(
                "timeout menunggu port CDP Chromium 127.0.0.1:{port} siap"
            ));
        };

        let mut ws = CdpWsClient::connect(&ws_url).await?;
        let _ = ws.call("Page.enable", json!({})).await;
        let _ = ws.call("Runtime.enable", json!({})).await;
        Ok(ActiveBrowser {
            child: Some(child),
            user_data_dir: Some(user_data_dir),
            ws,
            last_used: Instant::now(),
        })
    }

    async fn ensure_connected<'a>(
        guard: &'a mut Option<ActiveBrowser>,
        explicit_cdp_url: Option<&str>,
    ) -> Result<&'a mut ActiveBrowser> {
        let should_reset = match guard.as_ref() {
            None => true,
            Some(active) => active.last_used.elapsed() > Duration::from_secs(IDLE_TIMEOUT_SECS),
        };
        if should_reset {
            if let Some(mut old) = guard.take() {
                if let Some(ref mut ch) = old.child {
                    let _ = ch.kill().await;
                    let _ = ch.wait().await;
                }
                if let Some(ref dir) = old.user_data_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
            let cdp_from_env = std::env::var("SELEN_BROWSER_CDP_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let active = if let Some(u) = explicit_cdp_url {
                Self::connect_external(u).await?
            } else if let Some(ref env_u) = cdp_from_env {
                Self::connect_external(env_u).await?
            } else {
                Self::launch_local_headless().await?
            };
            *guard = Some(active);
        }
        let active = guard.as_mut().expect("active browser initialized");
        active.last_used = Instant::now();
        Ok(active)
    }
}

fn validate_loopback_cdp_arg(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| anyhow!("cdp_url tidak valid: {e}"))?;
    if !matches!(url.scheme(), "http" | "ws") {
        return Err(anyhow!("cdp_url hanya boleh memakai http:// atau ws://"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("cdp_url tanpa host"))?
        .to_ascii_lowercase();
    if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Err(anyhow!(
            "argumen cdp_url hanya diizinkan ke loopback lokal; untuk browser remote gunakan env SELEN_BROWSER_CDP_URL oleh pemilik"
        ));
    }
    Ok(())
}

fn build_snapshot_js(max_elements: usize) -> String {
    format!(
        r#"(function() {{
  const maxEl = {max_elements};
  const title = (document.title || '').trim();
  const url = location.href || '';
  const nodes = Array.from(document.querySelectorAll('a[href],button,input,textarea,select,[role="button"],[role="link"],[role="tab"]'));
  const items = [];
  const cssPath = (el) => {{
    if (el.id) return '#' + CSS.escape(el.id);
    const name = el.getAttribute('name');
    if (name) return el.tagName.toLowerCase() + '[name="' + name.replace(/"/g, '\\"') + '"]';
    const aria = el.getAttribute('aria-label');
    if (aria) return el.tagName.toLowerCase() + '[aria-label="' + aria.slice(0,40).replace(/"/g, '\\"') + '"]';
    const cls = (typeof el.className === 'string' ? el.className.trim().split(/\s+/).filter(Boolean).slice(0,2) : []);
    return el.tagName.toLowerCase() + (cls.length ? '.' + cls.map(c => CSS.escape(c)).join('.') : '');
  }};
  for (const el of nodes) {{
    if (items.length >= maxEl) break;
    const style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden') continue;
    const tag = el.tagName.toLowerCase();
    const type = el.getAttribute('type') || '';
    const label = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 80);
    const href = tag === 'a' ? (el.getAttribute('href') || '').slice(0, 100) : '';
    const sel = cssPath(el);
    let line = '[' + (items.length + 1) + '] <' + tag + (type ? ':' + type : '') + '> sel="' + sel + '"';
    if (label) line += ' "' + label + '"';
    if (href) line += ' -> ' + href;
    items.push(line);
  }}
  return 'Title: ' + title + '\nURL: ' + url + '\nElemen interaktif (' + items.length + '):\n' + items.join('\n');
}})()"#
    )
}

fn build_extract_text_js(selector: Option<&str>, max_chars: usize) -> String {
    let sel_json = serde_json::to_string(selector.unwrap_or("body")).unwrap_or_else(|_| "\"body\"".into());
    format!(
        r#"(function() {{
  const root = document.querySelector({sel_json}) || document.body;
  if (!root) return '';
  const txt = (root.innerText || root.textContent || '').replace(/[ \t]+/g, ' ').replace(/\n{{3,}}/g, '\n\n').trim();
  return txt.slice(0, {max_chars});
}})()"#
    )
}

fn build_extract_links_js(limit: usize) -> String {
    format!(
        r#"(function() {{
  const out = [];
  const seen = new Set();
  for (const a of document.querySelectorAll('a[href]')) {{
    if (out.length >= {limit}) break;
    const href = a.href || a.getAttribute('href') || '';
    if (!href || seen.has(href)) continue;
    seen.add(href);
    const txt = (a.innerText || a.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 80) || href;
    out.push('- [' + txt + '](' + href + ')');
  }}
  return out.join('\n');
}})()"#
    )
}

fn build_click_js(selector: Option<&str>, text_match: Option<&str>) -> String {
    let sel_json = serde_json::to_string(&selector.unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
    let txt_json = serde_json::to_string(&text_match.unwrap_or("")).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function() {{
  const sel = {sel_json};
  const txt = {txt_json}.toLowerCase();
  let el = sel ? document.querySelector(sel) : null;
  if (!el && txt) {{
    const cands = Array.from(document.querySelectorAll('button,a,[role="button"],input[type="submit"],input[type="button"]'));
    el = cands.find(c => ((c.innerText || c.value || c.getAttribute('aria-label') || '').toLowerCase().includes(txt)));
  }}
  if (!el) return 'ERR: elemen tidak ditemukan (' + (sel || txt) + ')';
  el.scrollIntoView({{ block: 'center', inline: 'center' }});
  el.click();
  return 'OK: klik ' + el.tagName.toLowerCase() + ' "' + ((el.innerText || el.value || '').replace(/\s+/g, ' ').trim().slice(0, 60)) + '"';
}})()"#
    )
}

fn build_fill_js(selector: &str, value: &str) -> String {
    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let val_json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function() {{
  const el = document.querySelector({sel_json});
  if (!el) return 'ERR: input tidak ditemukan: ' + {sel_json};
  el.focus();
  const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
  if (setter) setter.call(el, {val_json}); else el.value = {val_json};
  el.dispatchEvent(new Event('input', {{ bubbles: true }}));
  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return 'OK: isi ' + {sel_json};
}})()"#
    )
}

fn build_select_js(selector: &str, value: &str) -> String {
    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let val_json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function() {{
  const el = document.querySelector({sel_json});
  if (!el) return 'ERR: select tidak ditemukan: ' + {sel_json};
  el.value = {val_json};
  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return 'OK: select ' + {sel_json} + '=' + el.value;
}})()"#
    )
}

async fn wait_page_ready(ws: &mut CdpWsClient, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 15_000));
    while Instant::now() < deadline {
        if let Ok(v) = ws.eval_js("document.readyState").await {
            if matches!(v.as_str(), Some("complete" | "interactive")) {
                // Beri jeda singkat 250ms agar hidrasi JS/SPA selesai
                tokio::time::sleep(Duration::from_millis(250)).await;
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn execute_single_action(
    ws: &mut CdpWsClient,
    action: &Value,
    ctx: &Ctx,
) -> Result<String> {
    let op = action
        .get("op")
        .or_else(|| action.get("action"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| anyhow!("setiap aksi di 'actions' wajib memuat field 'op'"))?;

    match op.as_str() {
        "goto" | "navigate" | "open" => {
            let raw_url = action
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'goto' wajib menyertakan 'url'"))?;
            let valid = validate_browser_url(raw_url).await?;
            let nav = ws
                .call("Page.navigate", json!({ "url": valid.as_str() }))
                .await?;
            if let Some(err_txt) = nav.get("errorText").and_then(|v| v.as_str()) {
                return Err(anyhow!("navigasi gagal ({err_txt}) untuk {valid}"));
            }
            let wait_ms = action
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(10_000);
            wait_page_ready(ws, wait_ms).await;
            let title = ws
                .eval_js("document.title || ''")
                .await
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            Ok(format!("goto {} — title: \"{}\"", valid.as_str(), title.trim()))
        }
        "wait" | "wait_ms" => {
            let ms = action
                .get("ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(2_000)
                .clamp(50, 15_000);
            if let Some(sel) = action.get("selector").and_then(|v| v.as_str()) {
                let sel_json = serde_json::to_string(sel)?;
                let deadline = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < deadline {
                    let found = ws
                        .eval_js(&format!("Boolean(document.querySelector({sel_json}))"))
                        .await
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if found {
                        return Ok(format!("wait: selector '{sel}' muncul"));
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                Ok(format!("wait: selector '{sel}' belum muncul setelah {ms}ms"))
            } else {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(format!("wait: {ms}ms"))
            }
        }
        "snapshot" => {
            let max_el = action
                .get("max_elements")
                .and_then(|v| v.as_u64())
                .unwrap_or(40)
                .clamp(5, 80) as usize;
            let v = ws.eval_js(&build_snapshot_js(max_el)).await?;
            Ok(clip_chars(v.as_str().unwrap_or(""), 4_000))
        }
        "click" => {
            let sel = action.get("selector").and_then(|v| v.as_str());
            let txt = action.get("text").and_then(|v| v.as_str());
            if sel.is_none() && txt.is_none() {
                return Err(anyhow!("aksi 'click' wajib menyertakan 'selector' atau 'text'"));
            }
            let v = ws.eval_js(&build_click_js(sel, txt)).await?;
            Ok(format!(
                "{BLIND_JS_CLICK_MARKER} {} (catatan: klik JS langsung tidak membuktikan keterlihatan/jangkauan — pakai op 'tap' atau 'verify_flow' untuk bukti UI sah)",
                v.as_str().unwrap_or("click selesai")
            ))
        }
        "check_reachability" => {
            if let Some(vp) = action.get("viewport").and_then(|v| v.as_str()) {
                apply_viewport_preset(ws, vp).await?;
            }
            let mut targets: Vec<(Option<String>, Option<String>)> = Vec::new();
            if let Some(arr) = action.get("selectors").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        targets.push((Some(s.to_string()), None));
                    } else if let Some(obj) = item.as_object() {
                        targets.push((
                            obj.get("selector").and_then(|v| v.as_str()).map(String::from),
                            obj.get("text").and_then(|v| v.as_str()).map(String::from),
                        ));
                    }
                }
            }
            if targets.is_empty() {
                let sel = action.get("selector").and_then(|v| v.as_str()).map(String::from);
                let txt = action.get("text").and_then(|v| v.as_str()).map(String::from);
                if sel.is_none() && txt.is_none() {
                    return Err(anyhow!(
                        "aksi 'check_reachability' wajib menyertakan 'selector', 'text', atau 'selectors[]'"
                    ));
                }
                targets.push((sel, txt));
            }
            let mut reports = Vec::with_capacity(targets.len());
            let mut all_ok = true;
            for (sel, txt) in &targets {
                let probe = probe_element_reachability(ws, sel.as_deref(), txt.as_deref()).await?;
                if !probe.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false) {
                    all_ok = false;
                }
                reports.push(probe);
            }
            let tag = if all_ok {
                UI_REACHABILITY_VERIFIED_MARKER
            } else {
                UI_REACHABILITY_FAILED_MARKER
            };
            Ok(format!(
                "{tag} check_reachability ({} target, semua_terjangkau={all_ok}): {}",
                reports.len(),
                serde_json::to_string(&reports).unwrap_or_else(|_| "[]".into())
            ))
        }
        "tap" | "real_click" => {
            if let Some(vp) = action.get("viewport").and_then(|v| v.as_str()) {
                apply_viewport_preset(ws, vp).await?;
            }
            let sel = action.get("selector").and_then(|v| v.as_str());
            let txt = action.get("text").and_then(|v| v.as_str());
            if sel.is_none() && txt.is_none() {
                return Err(anyhow!("aksi 'tap' wajib menyertakan 'selector' atau 'text'"));
            }
            let expect_vis = action.get("expect_visible").and_then(|v| v.as_str());
            let probe = probe_element_reachability(ws, sel, txt).await?;
            let reachable = probe.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false);
            if !reachable {
                let reason = probe
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("elemen tidak terlihat atau tertutup");
                return Ok(format!(
                    "{UI_REACHABILITY_FAILED_MARKER} tap ditolak: {reason} | detail={}",
                    serde_json::to_string(&probe).unwrap_or_default()
                ));
            }
            let cx = probe.get("cx").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let cy = probe.get("cy").and_then(|v| v.as_f64()).unwrap_or(0.0);
            dispatch_real_tap_at(ws, cx, cy).await?;
            if let Some(exp_sel) = expect_vis {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let exp_probe = probe_element_reachability(ws, Some(exp_sel), None).await?;
                if !exp_probe.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false) {
                    let ereason = exp_probe
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("elemen target pasca-tap tidak terlihat");
                    return Ok(format!(
                        "{UI_REACHABILITY_FAILED_MARKER} tap @ ({cx:.0},{cy:.0}) terkirim tetapi expect_visible '{exp_sel}' gagal: {ereason}"
                    ));
                }
            }
            Ok(format!(
                "{UI_REACHABILITY_VERIFIED_MARKER} tap koordinat nyata @ ({cx:.0},{cy:.0}) sukses (visible=true, elementFromPoint=ok)"
            ))
        }
        "verify_flow" => {
            if let Some(vp) = action.get("viewport").and_then(|v| v.as_str()) {
                apply_viewport_preset(ws, vp).await?;
            }
            let steps = action
                .get("steps")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("aksi 'verify_flow' wajib menyertakan array 'steps[]'"))?;
            if steps.is_empty() {
                return Err(anyhow!("aksi 'verify_flow' membutuhkan minimal 1 langkah pada 'steps[]'"));
            }
            let mut step_results: Vec<Value> = Vec::with_capacity(steps.len());
            let mut failed_reason: Option<String> = None;
            for (idx, st) in steps.iter().enumerate() {
                let kind = st
                    .get("action")
                    .or_else(|| st.get("op"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tap")
                    .to_ascii_lowercase();
                let sel = st.get("selector").and_then(|v| v.as_str());
                let txt = st.get("text").and_then(|v| v.as_str());
                let label = st
                    .get("label")
                    .and_then(|v| v.as_str())
                    .or(sel)
                    .or(txt)
                    .unwrap_or("langkah");
                let probe = probe_element_reachability(ws, sel, txt).await?;
                let reachable = probe.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false);
                if !reachable {
                    let r = probe
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tidak terlihat / tertutup");
                    step_results.push(json!({
                        "step": idx + 1,
                        "label": label,
                        "action": kind,
                        "ok": false,
                        "probe": probe
                    }));
                    failed_reason = Some(format!("langkah #{} ('{label}'): {r}", idx + 1));
                    break;
                }
                let cx = probe.get("cx").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let cy = probe.get("cy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let mut tapped = false;
                if matches!(kind.as_str(), "tap" | "click" | "real_click") {
                    dispatch_real_tap_at(ws, cx, cy).await?;
                    tapped = true;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                } else if kind == "fill" {
                    let val = st
                        .get("value")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    dispatch_real_tap_at(ws, cx, cy).await?;
                    if let Some(s) = sel {
                        let _ = ws.eval_js(&build_fill_js(s, val)).await?;
                    }
                    tapped = true;
                }
                if let Some(exp_sel) = st.get("expect_visible").and_then(|v| v.as_str()) {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let exp_probe = probe_element_reachability(ws, Some(exp_sel), None).await?;
                    if !exp_probe.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false) {
                        let er = exp_probe
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tidak terlihat");
                        step_results.push(json!({
                            "step": idx + 1,
                            "label": label,
                            "action": kind,
                            "ok": false,
                            "expect_visible": exp_sel,
                            "expect_probe": exp_probe
                        }));
                        failed_reason = Some(format!(
                            "langkah #{} ('{label}') expect_visible '{exp_sel}': {er}",
                            idx + 1
                        ));
                        break;
                    }
                }
                step_results.push(json!({
                    "step": idx + 1,
                    "label": label,
                    "action": kind,
                    "ok": true,
                    "visible": true,
                    "occluded": false,
                    "tapped_at": [cx.round(), cy.round()],
                    "tap_dispatched": tapped
                }));
            }
            if let Some(reason) = failed_reason {
                Ok(format!(
                    "{UI_REACHABILITY_FAILED_MARKER} verify_flow gagal ({}/{} langkah): {reason} | detail={}",
                    step_results.len().saturating_sub(1),
                    steps.len(),
                    serde_json::to_string(&step_results).unwrap_or_default()
                ))
            } else {
                Ok(format!(
                    "{UI_REACHABILITY_VERIFIED_MARKER} verify_flow LULUS ({}/{} langkah nyata: visible + elementFromPoint + CDP tap): {}",
                    steps.len(),
                    steps.len(),
                    serde_json::to_string(&step_results).unwrap_or_default()
                ))
            }
        }
        "fill" | "type" => {
            let sel = action
                .get("selector")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'fill' wajib menyertakan 'selector'"))?;
            let val = action
                .get("value")
                .or_else(|| action.get("text"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'fill' wajib menyertakan 'value'"))?;
            let v = ws.eval_js(&build_fill_js(sel, val)).await?;
            Ok(v.as_str().unwrap_or("fill selesai").to_string())
        }
        "select" => {
            let sel = action
                .get("selector")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'select' wajib menyertakan 'selector'"))?;
            let val = action
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'select' wajib menyertakan 'value'"))?;
            let v = ws.eval_js(&build_select_js(sel, val)).await?;
            Ok(v.as_str().unwrap_or("select selesai").to_string())
        }
        "press" => {
            let key = action
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("Enter");
            let code = match key {
                "Enter" => 13,
                "Escape" => 27,
                "Tab" => 9,
                "ArrowDown" => 40,
                "ArrowUp" => 38,
                _ => 0,
            };
            let _ = ws
                .call(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyDown",
                        "key": key,
                        "windowsVirtualKeyCode": code,
                        "nativeVirtualKeyCode": code,
                    }),
                )
                .await?;
            let _ = ws
                .call(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyUp",
                        "key": key,
                        "windowsVirtualKeyCode": code,
                        "nativeVirtualKeyCode": code,
                    }),
                )
                .await?;
            Ok(format!("press: {key}"))
        }
        "scroll" => {
            let js = if let Some(dir) = action.get("direction").and_then(|v| v.as_str()) {
                match dir.to_ascii_lowercase().as_str() {
                    "bottom" => "window.scrollTo(0, document.body.scrollHeight); window.scrollY".to_string(),
                    "top" => "window.scrollTo(0, 0); window.scrollY".to_string(),
                    "up" => "window.scrollBy(0, -600); window.scrollY".to_string(),
                    _ => "window.scrollBy(0, 600); window.scrollY".to_string(),
                }
            } else {
                let y = action.get("y").and_then(|v| v.as_i64()).unwrap_or(600);
                format!("window.scrollBy(0, {y}); window.scrollY")
            };
            let y_now = ws.eval_js(&js).await?;
            Ok(format!("scroll -> y={y_now}"))
        }
        "extract_text" | "text" => {
            let sel = action.get("selector").and_then(|v| v.as_str());
            let max_c = action
                .get("max_chars")
                .and_then(|v| v.as_u64())
                .unwrap_or(4_000)
                .clamp(200, MAX_EXTRACT_CHARS as u64) as usize;
            let v = ws.eval_js(&build_extract_text_js(sel, max_c)).await?;
            Ok(clip_chars(v.as_str().unwrap_or(""), max_c))
        }
        "extract_links" | "links" => {
            let limit = action
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(25)
                .clamp(1, 60) as usize;
            let v = ws.eval_js(&build_extract_links_js(limit)).await?;
            Ok(clip_chars(v.as_str().unwrap_or("(tidak ada tautan)"), 3_000))
        }
        "screenshot" => {
            let taken = ctx
                .visual_review_screenshots
                .load(std::sync::atomic::Ordering::SeqCst);
            if taken >= MAX_VISUAL_REVIEW_SCREENSHOTS {
                return Ok(format!(
                    "Batas tinjau visual tercapai ({taken}/{MAX_VISUAL_REVIEW_SCREENSHOTS} tangkapan layar pada giliran ini) — lakukan perbaikan dari temuan visual yang sudah ada tanpa mengambil tangkapan layar tambahan."
                ));
            }
            if let Some(vp) = action.get("viewport").and_then(|v| v.as_str()) {
                apply_viewport_preset(ws, vp).await?;
            }
            let full_page = action
                .get("full_page")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let rel_path = action
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let ts = chrono::Utc::now().format("%Y%m%d_%H%M%S");
                    format!(".selencode/previews/browser_{ts}.png")
                });
            let resolved = resolve_in_sandbox(&ctx.cwd, Path::new(&rel_path))?;
            if is_secret_file(&resolved) {
                return Err(anyhow!("jalur screenshot ditolak: file rahasia"));
            }
            if let Some(parent) = resolved.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let res = ws
                .call(
                    "Page.captureScreenshot",
                    json!({
                        "format": "png",
                        "captureBeyondViewport": full_page,
                    }),
                )
                .await?;
            let b64 = res
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("CDP Page.captureScreenshot tidak mengembalikan data PNG"))?;
            let bytes = decode_base64(b64)?;
            std::fs::write(&resolved, &bytes)?;
            let new_cnt = ctx
                .visual_review_screenshots
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            Ok(format!(
                "screenshot tersimpan ({new_cnt}/{MAX_VISUAL_REVIEW_SCREENSHOTS}): {} ({} byte) — periksa dengan read_file untuk tinjau visual lalu poles bila ada cacat kasat mata",
                resolved.display(),
                bytes.len()
            ))
        }
        "eval" => {
            let js = action
                .get("js")
                .or_else(|| action.get("expression"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("aksi 'eval' wajib menyertakan 'js'"))?;
            let v = ws.eval_js(js).await?;
            let formatted = match v {
                Value::String(s) => s,
                other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
            };
            Ok(clip_chars(&formatted, MAX_EVAL_CHARS))
        }
        other => Err(anyhow!(
            "aksi browser_exec tidak dikenal: '{other}' (pilihan: goto, wait, snapshot, check_reachability, tap, verify_flow, click, fill, select, press, scroll, extract_text, extract_links, screenshot, eval, close)"
        )),
    }
}

/// Bangun skrip JS pemeriksa jangkauan nyata satu elemen (`v0.5.78`):
/// memeriksa keberadaan, keterlihatan penuh (`display`, `visibility`, `opacity`, `rect`, rantai induk),
/// menggulir ke viewport, menghitung titik tengah `(cx, cy)`, dan menguji `document.elementFromPoint(cx, cy)`
/// untuk memastikan titik klik tidak tertutup elemen lain.
pub fn build_reachability_probe_js(selector: Option<&str>, text: Option<&str>) -> String {
    let sel_json = selector
        .and_then(|s| serde_json::to_string(s).ok())
        .unwrap_or_else(|| "null".to_string());
    let txt_json = text
        .and_then(|s| serde_json::to_string(s).ok())
        .unwrap_or_else(|| "null".to_string());
    format!(
        r#"(() => {{
  const sel = {sel_json};
  const txt = {txt_json};
  let el = null;
  if (sel) {{
    try {{ el = document.querySelector(sel); }} catch (e) {{
      return JSON.stringify({{ selector: sel, exists: false, visible: false, occluded: false, reachable: false, reason: 'selector tidak valid: ' + e.message }});
    }}
  }}
  if (!el && txt) {{
    const low = txt.toLowerCase();
    const cands = Array.from(document.querySelectorAll('button,a,input,select,textarea,[role="button"],[onclick]'));
    el = cands.find(c => ((c.innerText || c.textContent || c.getAttribute('aria-label') || '').trim().toLowerCase().includes(low))) || null;
  }}
  if (!el) {{
    return JSON.stringify({{ selector: sel || txt, exists: false, visible: false, occluded: false, reachable: false, reason: 'elemen tidak ditemukan di DOM' }});
  }}
  const describe = (node) => {{
    if (!node) return 'null';
    const tag = (node.tagName || 'node').toLowerCase();
    const id = node.id ? '#' + node.id : '';
    const cls = typeof node.className === 'string' && node.className.trim()
      ? '.' + node.className.trim().split(/\s+/).slice(0, 2).join('.')
      : '';
    return tag + id + cls;
  }};
  let cur = el;
  while (cur && cur.nodeType === 1) {{
    const st = window.getComputedStyle(cur);
    if (st.display === 'none') {{
      return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: false, reachable: false, reason: 'tersembunyi (display:none pada ' + describe(cur) + ')' }});
    }}
    if (st.visibility === 'hidden' || st.visibility === 'collapse') {{
      return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: false, reachable: false, reason: 'tersembunyi (visibility:' + st.visibility + ' pada ' + describe(cur) + ')' }});
    }}
    if (parseFloat(st.opacity || '1') <= 0.01) {{
      return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: false, reachable: false, reason: 'tidak terlihat (opacity:0 pada ' + describe(cur) + ')' }});
    }}
    if (cur.hasAttribute('inert')) {{
      return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: false, reachable: false, reason: 'tidak interaktif (inert pada ' + describe(cur) + ')' }});
    }}
    cur = cur.parentElement;
  }}
  try {{ el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
  const r = el.getBoundingClientRect();
  if (!r || r.width < 1 || r.height < 1) {{
    return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: false, reachable: false, reason: 'ukuran elemen nol (' + Math.round(r ? r.width : 0) + 'x' + Math.round(r ? r.height : 0) + ')' }});
  }}
  const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
  const vh = window.innerHeight || document.documentElement.clientHeight || 800;
  const cx = r.left + r.width / 2;
  const cy = r.top + r.height / 2;
  if (cx < 0 || cy < 0 || cx > vw || cy > vh) {{
    return JSON.stringify({{ selector: sel || txt, exists: true, visible: false, occluded: true, occluded_by: 'outside-viewport', cx: Math.round(cx), cy: Math.round(cy), reachable: false, reason: 'titik tengah di luar viewport (' + Math.round(cx) + ',' + Math.round(cy) + ' vs ' + vw + 'x' + vh + ')' }});
  }}
  const hit = document.elementFromPoint(cx, cy);
  const hitOk = Boolean(hit && (hit === el || el.contains(hit) || hit.contains(el) && el.tagName === 'SPAN'));
  if (!hitOk) {{
    const cov = describe(hit);
    return JSON.stringify({{ selector: sel || txt, exists: true, visible: true, occluded: true, occluded_by: cov, cx: Math.round(cx), cy: Math.round(cy), reachable: false, reason: 'titik klik (' + Math.round(cx) + ',' + Math.round(cy) + ') tertutup oleh ' + cov }});
  }}
  return JSON.stringify({{ selector: sel || txt, exists: true, visible: true, occluded: false, occluded_by: null, cx: cx, cy: cy, width: Math.round(r.width), height: Math.round(r.height), reachable: true, reason: 'ok' }});
}})()"#
    )
}

async fn probe_element_reachability(
    ws: &mut CdpWsClient,
    selector: Option<&str>,
    text: Option<&str>,
) -> Result<Value> {
    let raw = ws.eval_js(&build_reachability_probe_js(selector, text)).await?;
    let s = raw.as_str().unwrap_or("{}");
    serde_json::from_str::<Value>(s).or_else(|_| {
        Ok(json!({
            "selector": selector.or(text).unwrap_or(""),
            "exists": false,
            "visible": false,
            "occluded": false,
            "reachable": false,
            "reason": "gagal membaca hasil probe jangkauan"
        }))
    })
}

async fn dispatch_real_tap_at(ws: &mut CdpWsClient, cx: f64, cy: f64) -> Result<()> {
    let _ = ws
        .call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseMoved",
                "x": cx,
                "y": cy,
                "button": "none",
                "clickCount": 0
            }),
        )
        .await?;
    let _ = ws
        .call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": cx,
                "y": cy,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;
    let _ = ws
        .call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": cx,
                "y": cy,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;
    Ok(())
}

async fn apply_viewport_preset(ws: &mut CdpWsClient, viewport: &str) -> Result<()> {
    let low = viewport.trim().to_ascii_lowercase();
    let (w, h, mobile) = if low == "mobile" || low == "phone" || low == "390x844" {
        (MOBILE_VIEWPORT_W, MOBILE_VIEWPORT_H, true)
    } else if low == "desktop" || low == "1280x800" {
        (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H, false)
    } else {
        return Ok(());
    };
    let _ = ws
        .call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": w,
                "height": h,
                "deviceScaleFactor": if mobile { 2 } else { 1 },
                "mobile": mobile
            }),
        )
        .await?;
    Ok(())
}

pub struct BrowserExec;

#[async_trait]
impl Tool for BrowserExec {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_exec".into(),
            description: "Otomasi browser headless Chromium ringan via CDP (adaptasi Hermes `browser_exec`). \
Gabungkan beberapa aksi sekaligus dalam `actions[]` (hemat token): \
`goto`, `wait`, `snapshot`, `check_reachability` (uji ada+terlihat+elementFromPoint), \
`tap` (ketukan koordinat CDP nyata setelah uji jangkauan — WAJIB untuk verifikasi UI sah), \
`verify_flow` (uji seluruh alur inti UI dalam 1 panggilan: visible + elementFromPoint + ketukan koordinat CDP nyata), \
`click` (klik JS langsung, BUKAN bukti UI sah), `fill`, `select`, `press`, `scroll`, \
`extract_text`, `extract_links`, `screenshot` (opsional `viewport:\"mobile\"|\"desktop\"`, maks 2/giliran untuk poles desain), `eval`, `close`. \
Sesi tab/cookie terjaga antar panggilan hingga idle 3 menit atau `keep_session=false`."
                .into(),
            parameters: schema(
                json!({
                    "url": {
                        "type": "string",
                        "description": "URL awal (http/https) yang langsung dibuka sebelum menjalankan actions[]"
                    },
                    "actions": {
                        "type": "array",
                        "description": "Daftar aksi berurutan (maks 20) yang dijalankan dalam 1 panggilan",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {
                                    "type": "string",
                                    "enum": ["goto", "wait", "snapshot", "check_reachability", "tap", "verify_flow", "click", "fill", "select", "press", "scroll", "extract_text", "extract_links", "screenshot", "eval", "close"]
                                },
                                "url": { "type": "string" },
                                "selector": { "type": "string" },
                                "selectors": { "type": "array", "items": { "type": "string" } },
                                "steps": { "type": "array", "items": { "type": "object" } },
                                "expect_visible": { "type": "string" },
                                "viewport": { "type": "string", "enum": ["mobile", "desktop"] },
                                "text": { "type": "string" },
                                "value": { "type": "string" },
                                "key": { "type": "string" },
                                "direction": { "type": "string" },
                                "y": { "type": "integer" },
                                "ms": { "type": "integer" },
                                "max_elements": { "type": "integer" },
                                "max_chars": { "type": "integer" },
                                "limit": { "type": "integer" },
                                "path": { "type": "string" },
                                "full_page": { "type": "boolean" },
                                "js": { "type": "string" }
                            },
                            "required": ["op"]
                        }
                    },
                    "keep_session": {
                        "type": "boolean",
                        "description": "Pertahankan tab/cookie untuk langkah berikut (default: true; false = tutup Chromium segera)"
                    },
                    "cdp_url": {
                        "type": "string",
                        "description": "Opsional: endpoint CDP loopback lokal (http://127.0.0.1:PORT atau ws://127.0.0.1:PORT/...)"
                    }
                }),
                &[],
            ),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let initial_url = str_arg(&args, "url").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let keep_session = args
            .get("keep_session")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let explicit_cdp = str_arg(&args, "cdp_url")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref u) = explicit_cdp {
            validate_loopback_cdp_arg(u)?;
        }

        let mut actions: Vec<Value> = args
            .get("actions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        // Kasus khusus: hanya minta tutup sesi browser
        if initial_url.is_none()
            && actions.len() == 1
            && actions[0]
                .get("op")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("close"))
        {
            ctx.browser_sessions.close().await;
            return Ok("Sesi browser ditutup dan RAM dibebaskan.".to_string());
        }

        if let Some(ref u) = initial_url {
            // Validasi URL di awal sebelum meluncurkan Chromium
            validate_browser_url(u).await?;
            if actions.is_empty() {
                actions.push(json!({ "op": "goto", "url": u }));
                actions.push(json!({ "op": "extract_text", "max_chars": 3_000 }));
                actions.push(json!({ "op": "snapshot", "max_elements": 25 }));
            } else {
                let first_is_goto = actions
                    .first()
                    .and_then(|a| a.get("op"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "goto" | "navigate" | "open"));
                if !first_is_goto {
                    actions.insert(0, json!({ "op": "goto", "url": u }));
                }
            }
        }

        if actions.is_empty() {
            return Err(anyhow!(
                "berikan minimal 'url' atau 'actions[]' untuk menjalankan browser_exec"
            ));
        }
        if actions.len() > MAX_BATCH_ACTIONS {
            return Err(anyhow!(
                "terlalu banyak aksi dalam 1 panggilan ({} > maks {MAX_BATCH_ACTIONS})",
                actions.len()
            ));
        }

        // Validasi semua URL di aksi `goto` sebelum meluncurkan proses Chromium
        for act in &actions {
            let op = act
                .get("op")
                .or_else(|| act.get("action"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if matches!(op.to_ascii_lowercase().as_str(), "goto" | "navigate" | "open") {
                if let Some(u) = act.get("url").and_then(|v| v.as_str()) {
                    validate_browser_url(u).await?;
                }
            }
        }

        let mut close_requested = !keep_session;
        let mut results: Vec<String> = Vec::with_capacity(actions.len());
        {
            let mut guard = ctx.browser_sessions.inner.lock().await;
            let active =
                BrowserSessionManager::ensure_connected(&mut guard, explicit_cdp.as_deref())
                    .await?;
            for (idx, act) in actions.iter().enumerate() {
                let op = act
                    .get("op")
                    .or_else(|| act.get("action"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if op.eq_ignore_ascii_case("close") {
                    close_requested = true;
                    results.push(format!("[{}] close: sesi dijadwalkan tutup", idx + 1));
                    break;
                }
                match execute_single_action(&mut active.ws, act, ctx).await {
                    Ok(out) => results.push(format!("[{}] {}", idx + 1, out)),
                    Err(e) => {
                        results.push(format!("[{}] ERROR: {e}", idx + 1));
                        break;
                    }
                }
            }
            active.last_used = Instant::now();
        }

        if close_requested {
            ctx.browser_sessions.close().await;
        }

        let combined = redact_secrets(&results.join("\n\n"));
        Ok(clip_chars(&combined, MAX_TOTAL_OUTPUT_CHARS))
    }
}
