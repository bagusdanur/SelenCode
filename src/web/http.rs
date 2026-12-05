//! Parser HTTP/1.1 & penulis respons/SSE murni berbasis Tokio (nol dependensi crate tambahan).

use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Batas body untuk rute JSON biasa (Audit S6: 2 MiB dengan balasan 413 rapi).
pub const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Batas body khusus rute `/api/uploads` (mendukung berkas ter-decode hingga 15 MiB + overhead base64).
pub const MAX_UPLOAD_BODY_BYTES: usize = 24 * 1024 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// CSP default yang ketat: menolak framing clickjacking (`frame-ancestors 'none'`) & objek eksternal (Audit S4).
pub const DEFAULT_CSP_HEADER: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com data:; img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

#[derive(Debug)]
pub enum HttpReadError {
    PayloadTooLarge { limit: usize },
    Other(anyhow::Error),
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub peer_addr: SocketAddr,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn ok_json(value: &serde_json::Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status: 200,
            reason: "OK",
            headers: vec![
                ("Content-Type".into(), "application/json; charset=utf-8".into()),
                ("Cache-Control".into(), "no-store".into()),
            ],
            body,
        }
    }

    pub fn json_status(status: u16, reason: &'static str, value: &serde_json::Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason,
            headers: vec![
                ("Content-Type".into(), "application/json; charset=utf-8".into()),
                ("Cache-Control".into(), "no-store".into()),
            ],
            body,
        }
    }

    pub fn ok_bytes(content_type: &str, body: Vec<u8>, cache_control: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![
                ("Content-Type".into(), content_type.into()),
                ("Cache-Control".into(), cache_control.into()),
            ],
            body,
        }
    }

    pub fn ok_html(html: &str) -> Self {
        Self::ok_bytes(
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
            "no-cache, no-store, must-revalidate",
        )
    }

    pub fn redirect(location: &str) -> Self {
        Self {
            status: 303,
            reason: "See Other",
            headers: vec![
                ("Location".into(), location.into()),
                ("Cache-Control".into(), "no-store".into()),
            ],
            body: Vec::new(),
        }
    }

    pub fn forbidden_html(msg: &str) -> Self {
        Self {
            status: 403,
            reason: "Forbidden",
            headers: vec![
                ("Content-Type".into(), "text/html; charset=utf-8".into()),
                ("Cache-Control".into(), "no-store".into()),
            ],
            body: msg.as_bytes().to_vec(),
        }
    }

    pub fn not_found() -> Self {
        Self::json_status(404, "Not Found", &serde_json::json!({"error": "Not found"}))
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_hsts(mut self, enabled: bool) -> Self {
        if enabled {
            let has_hsts = self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("strict-transport-security"));
            if !has_hsts {
                self.headers.push((
                    "Strict-Transport-Security".into(),
                    "max-age=31536000; includeSubDomains".into(),
                ));
            }
        }
        self
    }

    pub async fn write_to(self, stream: &mut TcpStream) -> Result<()> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nPermissions-Policy: camera=(), microphone=(), geolocation=()\r\nContent-Security-Policy: {}\r\n",
            self.status,
            self.reason,
            self.body.len(),
            DEFAULT_CSP_HEADER,
        );
        for (k, v) in &self.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await?;
        if !self.body.is_empty() {
            stream.write_all(&self.body).await?;
        }
        stream.flush().await?;
        Ok(())
    }
}

/// Penulis Server-Sent Events (SSE) real-time menggunakan `Transfer-Encoding: chunked`.
pub struct SseWriter<'a> {
    stream: &'a mut TcpStream,
}

impl<'a> SseWriter<'a> {
    pub async fn start(stream: &'a mut TcpStream) -> Result<Self> {
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream; charset=utf-8\r\n",
            "Cache-Control: no-cache, no-transform\r\n",
            "Connection: close\r\n",
            "X-Content-Type-Options: nosniff\r\n",
            "X-Frame-Options: DENY\r\n",
            "Referrer-Policy: no-referrer\r\n",
            "X-Accel-Buffering: no\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n"
        );
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        Ok(Self { stream })
    }

    pub async fn send_json(&mut self, value: &serde_json::Value) -> Result<()> {
        let payload = format!("data: {}\n\n", serde_json::to_string(value)?);
        let chunk = format!("{:x}\r\n{}\r\n", payload.len(), payload);
        self.stream.write_all(chunk.as_bytes()).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub async fn send_event(&mut self, event_name: &str, value: &serde_json::Value) -> Result<()> {
        let payload = format!(
            "event: {event_name}\ndata: {}\n\n",
            serde_json::to_string(value)?
        );
        let chunk = format!("{:x}\r\n{}\r\n", payload.len(), payload);
        self.stream.write_all(chunk.as_bytes()).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub async fn send_keepalive(&mut self) -> Result<()> {
        let payload = ": keepalive\n\n";
        let chunk = format!("{:x}\r\n{payload}\r\n", payload.len());
        self.stream.write_all(chunk.as_bytes()).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub async fn finish(self) -> Result<()> {
        self.stream.write_all(b"0\r\n\r\n").await?;
        self.stream.flush().await?;
        Ok(())
    }
}

/// Decode persen URL sederhana (`%XX` + `+` -> spasi pada query string).
pub fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(v) = u8::from_str_radix(hex, 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Parse query string `?a=1&b=2` ke `HashMap`.
pub fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = url_decode(it.next().unwrap_or(""));
        let v = url_decode(it.next().unwrap_or(""));
        if !k.is_empty() {
            map.insert(k, v);
        }
    }
    map
}

/// Baca 1 request HTTP/1.1 lengkap dari `TcpStream` dengan batas waktu header & body
/// serta pembedaan batas body 2 MiB (JSON biasa) vs 24 MiB (`/api/uploads`) yang mengembalikan
/// `HttpReadError::PayloadTooLarge` agar server dapat membalas HTTP 413 rapi (Audit S6).
pub async fn read_http_request_checked(
    stream: &mut TcpStream,
    peer_addr: SocketAddr,
) -> std::result::Result<Option<HttpRequest>, HttpReadError> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = tokio::time::timeout(HEADER_READ_TIMEOUT, async {
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok::<Option<usize>, anyhow::Error>(Some(pos + 4));
            }
            if buf.len() >= MAX_HEADER_BYTES {
                return Err(anyhow!("HTTP header terlalu besar"));
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err(anyhow!("EOF sebelum akhir header HTTP"));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    })
    .await
    .map_err(|_| HttpReadError::Other(anyhow!("timeout membaca header HTTP")))?
    .map_err(HttpReadError::Other)?;
    let Some(header_end) = header_end else {
        return Ok(None);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| HttpReadError::Other(anyhow!("request line kosong")))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpReadError::Other(anyhow!("method kosong")))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| HttpReadError::Other(anyhow!("target kosong")))?;

    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, parse_query(q)),
        None => (target, HashMap::new()),
    };
    let path = url_decode(raw_path);

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let body_limit = if path == "/api/uploads" {
        MAX_UPLOAD_BODY_BYTES
    } else {
        MAX_JSON_BODY_BYTES
    };
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len > body_limit {
        return Err(HttpReadError::PayloadTooLarge { limit: body_limit });
    }

    let mut body = buf[header_end..].to_vec();
    if body.len() < content_len {
        tokio::time::timeout(BODY_READ_TIMEOUT, async {
            while body.len() < content_len {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Err(anyhow!("EOF sebelum seluruh HTTP body terbaca"));
                }
                let need = content_len - body.len();
                body.extend_from_slice(&tmp[..n.min(need)]);
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|_| HttpReadError::Other(anyhow!("timeout membaca HTTP body")))?
        .map_err(HttpReadError::Other)?;
    }
    body.truncate(content_len);

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        peer_addr,
    }))
}

pub async fn read_http_request(
    stream: &mut TcpStream,
    peer_addr: SocketAddr,
) -> Result<Option<HttpRequest>> {
    match read_http_request_checked(stream, peer_addr).await {
        Ok(v) => Ok(v),
        Err(HttpReadError::PayloadTooLarge { limit }) => {
            Err(anyhow!("HTTP body melebihi batas {} byte", limit))
        }
        Err(HttpReadError::Other(e)) => Err(e),
    }
}
