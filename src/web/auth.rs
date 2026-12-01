//! Autentikasi non-localhost untuk `selen web` (kontrak keamanan `PLAN-WEB-UI.md`):
//! - Request localhost langsung (`127.0.0.1`/`::1` tanpa header proxy `cf-connecting-ip`/`x-forwarded-for`)
//!   langsung lolos untuk kemudahan akses lokal & healthcheck.
//! - Request non-localhost (mis. lewat Cloudflare Tunnel / reverse proxy / bind LAN) WAJIB
//!   terautentikasi memakai cookie `selen_auth` (`HttpOnly; SameSite=Lax`) atau header
//!   `Authorization: Bearer <token>` dengan perbandingan constant-time.
//! - Tidak ada mode tanpa login untuk akses non-localhost: jika token belum diset, balas `403`.

use serde::Serialize;
use std::collections::HashMap;
use std::net::IpAddr;

pub const AUTH_COOKIE_NAME: &str = "selen_auth";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatusInfo {
    pub configured: bool,
    pub is_localhost: bool,
    pub authenticated: bool,
    pub session_active: bool,
    pub requires_auth: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDecision {
    AllowLocalhost,
    AllowAuthenticated,
    AllowPublicAsset,
    DenyUnconfigured403,
    UnauthorizedApi401,
    RedirectLogin303,
}

/// Perbandingan byte constant-time (tanpa dependensi crate tambahan).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_host_only(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return format!("[{}]", &rest[..end]);
        }
    }
    trimmed
        .split(':')
        .next()
        .unwrap_or(&trimmed)
        .trim()
        .to_string()
}

/// Deteksi apakah request berasal langsung dari loopback tanpa proxy eksternal.
pub fn is_direct_localhost(peer_ip: IpAddr, headers: &HashMap<String, String>) -> bool {
    if !peer_ip.is_loopback() {
        return false;
    }
    let has_proxy_header = headers.contains_key("cf-connecting-ip")
        || headers.contains_key("x-forwarded-for")
        || headers.contains_key("x-real-ip")
        || headers.contains_key("true-client-ip");
    if has_proxy_header {
        return false;
    }
    if let Some(host) = headers.get("host") {
        let host_only = extract_host_only(host);
        if !matches!(
            host_only.as_str(),
            "127.0.0.1" | "localhost" | "[::1]" | "::1" | ""
        ) {
            return false;
        }
    }
    true
}

/// Cegah serangan CSRF lintas-asal (termasuk `fetch(..., { mode: 'no-cors' })` dari tab browser lain
/// ke `127.0.0.1:4320`) pada seluruh endpoint pengubah state `/api/*`.
pub fn check_csrf_origin(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
) -> Result<(), &'static str> {
    if !path.starts_with("/api/")
        || !matches!(method, "POST" | "PUT" | "DELETE" | "PATCH")
    {
        return Ok(());
    }
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let low = sfs.trim().to_ascii_lowercase();
        if low == "cross-site" {
            return Err("Permintaan lintas-situs (Sec-Fetch-Site: cross-site) ditolak.");
        }
    }
    if let Some(origin) = headers.get("origin") {
        let trimmed = origin.trim();
        if trimmed.eq_ignore_ascii_case("null") || trimmed.is_empty() {
            return Err("Header Origin tidak valid (null/kosong) ditolak.");
        }
        let origin_auth = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .unwrap_or(trimmed)
            .split('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let Some(host_hdr) = headers.get("host") else {
            return Err("Header Host tidak ditemukan saat memvalidasi Origin.");
        };
        let host_auth = host_hdr.trim().to_ascii_lowercase();
        if origin_auth != host_auth {
            return Err("Permintaan lintas-asal (Origin tidak cocok dengan Host) ditolak.");
        }
    }
    Ok(())
}

/// Ekstrak nilai cookie bernama `name` dari header `Cookie`.
pub fn extract_cookie(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        let mut it = part.trim().splitn(2, '=');
        let k = it.next()?.trim();
        let v = it.next()?.trim();
        if k == name && !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

/// Ekstrak token Bearer dari header `Authorization`.
pub fn extract_bearer(headers: &HashMap<String, String>) -> Option<String> {
    let raw = headers.get("authorization")?.trim();
    let rest = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?;
    let tok = rest.trim();
    if tok.is_empty() {
        None
    } else {
        Some(tok.to_string())
    }
}

/// Cek apakah request membawa cookie atau Bearer token yang cocok dengan `expected_token`.
pub fn has_valid_session(headers: &HashMap<String, String>, expected_token: Option<&str>) -> bool {
    let Some(expected) = expected_token.map(str::trim).filter(|t| !t.is_empty()) else {
        return false;
    };
    if let Some(bearer) = extract_bearer(headers) {
        if constant_time_eq(&bearer, expected) {
            return true;
        }
    }
    if let Some(cookie) = extract_cookie(headers, AUTH_COOKIE_NAME) {
        if constant_time_eq(&cookie, expected) {
            return true;
        }
    }
    false
}

/// Aset PWA, bundel statis SPA (`/_app/*`), & endpoint auth yang harus selalu lolos agar
/// browser bisa memverifikasi manifest PWA dan merender halaman `/login` sebelum login.
pub fn is_public_path(path: &str) -> bool {
    matches!(
        path,
        "/login"
            | "/manifest.webmanifest"
            | "/sw.js"
            | "/favicon.svg"
            | "/api/auth/login"
            | "/api/auth/logout"
            | "/api/auth/status"
    ) || path.starts_with("/icons/")
        || path.starts_with("/_app/")
}

/// Evaluasi kebijakan autentikasi untuk satu request HTTP.
pub fn evaluate_auth(
    path: &str,
    peer_ip: IpAddr,
    headers: &HashMap<String, String>,
    expected_token: Option<&str>,
) -> AuthDecision {
    let configured = expected_token.map(str::trim).is_some_and(|t| !t.is_empty());
    let local = is_direct_localhost(peer_ip, headers);
    let session_ok = has_valid_session(headers, expected_token);

    if is_public_path(path) {
        // Jika non-localhost & token belum diset, `/login` & `/api/auth/login` tetap tolak 403
        // kecuali aset manifest/ikon PWA & `/api/auth/status`.
        if !local
            && !configured
            && matches!(path, "/login" | "/api/auth/login")
        {
            return AuthDecision::DenyUnconfigured403;
        }
        return AuthDecision::AllowPublicAsset;
    }
    if local {
        return AuthDecision::AllowLocalhost;
    }
    if !configured {
        return AuthDecision::DenyUnconfigured403;
    }
    if session_ok {
        return AuthDecision::AllowAuthenticated;
    }
    if path.starts_with("/api/") {
        AuthDecision::UnauthorizedApi401
    } else {
        AuthDecision::RedirectLogin303
    }
}

pub fn build_auth_status(
    peer_ip: IpAddr,
    headers: &HashMap<String, String>,
    expected_token: Option<&str>,
) -> AuthStatusInfo {
    let configured = expected_token.map(str::trim).is_some_and(|t| !t.is_empty());
    let is_localhost = is_direct_localhost(peer_ip, headers);
    let session_active = has_valid_session(headers, expected_token);
    let authenticated = is_localhost || session_active;
    AuthStatusInfo {
        configured,
        is_localhost,
        authenticated,
        session_active,
        requires_auth: !is_localhost,
    }
}

/// Header `Set-Cookie` aman untuk login.
pub fn build_login_cookie(token: &str, secure: bool) -> String {
    let mut c = format!(
        "{AUTH_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"
    );
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// Header `Set-Cookie` untuk menghapus sesi login.
pub fn build_logout_cookie() -> String {
    format!("{AUTH_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
}
