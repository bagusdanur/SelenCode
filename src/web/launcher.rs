//! Helper peluncur `selen web` (v0.5.43):
//! - Pemetaan perintah buka-browser lintas platform (Termux `termux-open-url` + fallback `am start`,
//!   Windows `cmd /C start`, macOS `open`, Linux desktop `xdg-open`) sambil aman di SSH/headless.
//! - Deteksi IP LAN IPv4 murni stdlib (tanpa crate baru, tanpa kirim paket keluar) untuk `--host 0.0.0.0`.
//! - Fallback port otomatis (`4320..=4330`) bila `--port` tidak dikunci eksplisit.
//! - Format banner startup yang rapi + shortcut interaktif (`o` buka browser, `q`/Ctrl+C berhenti).

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};

pub const DEFAULT_WEB_PORT: u16 = 4320;
pub const FALLBACK_PORT_SPAN: u16 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserOpenPlan {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEnvironment {
    pub os: &'static str,
    pub is_termux: bool,
    pub is_ssh: bool,
    pub has_gui_display: bool,
}

impl LaunchEnvironment {
    pub fn detect() -> Self {
        let is_termux = std::env::var_os("TERMUX_VERSION").is_some()
            || std::env::var("PREFIX").is_ok_and(|p| p.contains("com.termux"));
        let is_ssh =
            std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
        let has_gui_display = std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some();
        Self {
            os: std::env::consts::OS,
            is_termux,
            is_ssh,
            has_gui_display,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDisplayUrls {
    pub local_url: String,
    pub network_url: Option<String>,
}

/// Menghitung URL lokal (selalu bisa dibuka browser, mis. `0.0.0.0` -> `127.0.0.1`)
/// dan URL jaringan LAN (jika server bind ke wildcard `0.0.0.0`/`::`).
pub fn build_display_urls(bound: SocketAddr, lan_ip: Option<IpAddr>) -> WebDisplayUrls {
    let port = bound.port();
    if bound.ip().is_unspecified() {
        let network_url = lan_ip
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
            .map(|ip| match ip {
                IpAddr::V4(v4) => format!("http://{v4}:{port}"),
                IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
            });
        WebDisplayUrls {
            local_url: format!("http://127.0.0.1:{port}"),
            network_url,
        }
    } else {
        let local_url = match bound.ip() {
            IpAddr::V4(v4) => format!("http://{v4}:{port}"),
            IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
        };
        WebDisplayUrls {
            local_url,
            network_url: None,
        }
    }
}

/// Mengambil IPv4 LAN utama lewat tabel routing OS tanpa mengirim paket ke internet.
pub fn detect_lan_ipv4() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// Daftar kandidat port yang dicoba saat bind:
/// - `requested = Some(p)` -> hanya `[p]` (ketat sesuai pilihan user)
/// - `requested = None` -> `[4320, 4321, ..., 4330]` (fallback otomatis bila bentrok)
pub fn candidate_ports(requested: Option<u16>) -> Vec<u16> {
    match requested {
        Some(p) => vec![p],
        None => (0..=FALLBACK_PORT_SPAN)
            .filter_map(|offset| DEFAULT_WEB_PORT.checked_add(offset))
            .collect(),
    }
}

/// Menentukan urutan perintah pembuka browser sesuai platform.
/// Mengembalikan kosong pada sesi SSH atau Linux headless agar tidak gagal berisik.
pub fn resolve_browser_commands(url: &str, env: &LaunchEnvironment) -> Vec<BrowserOpenPlan> {
    if env.is_ssh {
        return Vec::new();
    }
    if env.is_termux {
        return vec![
            BrowserOpenPlan {
                program: "termux-open-url".to_string(),
                args: vec![url.to_string()],
            },
            BrowserOpenPlan {
                program: "am".to_string(),
                args: vec![
                    "start".to_string(),
                    "--user".to_string(),
                    "0".to_string(),
                    "-a".to_string(),
                    "android.intent.action.VIEW".to_string(),
                    "-d".to_string(),
                    url.to_string(),
                ],
            },
        ];
    }
    match env.os {
        "windows" => vec![BrowserOpenPlan {
            program: "cmd".to_string(),
            args: vec![
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                url.to_string(),
            ],
        }],
        "macos" => vec![BrowserOpenPlan {
            program: "open".to_string(),
            args: vec![url.to_string()],
        }],
        _ if env.has_gui_display => vec![BrowserOpenPlan {
            program: "xdg-open".to_string(),
            args: vec![url.to_string()],
        }],
        _ => Vec::new(),
    }
}

/// Mencoba membuka browser secara non-blocking. Mengembalikan nama program pertama yang berhasil di-spawn.
pub fn try_open_browser(url: &str, env: &LaunchEnvironment) -> Option<String> {
    for plan in resolve_browser_commands(url, env) {
        let spawned = Command::new(&plan.program)
            .args(&plan.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return Some(plan.program);
        }
    }
    None
}

/// Menyusun kartu startup yang rapi untuk `selen web`.
pub fn format_startup_banner(
    version: &str,
    embedded_count: usize,
    urls: &WebDisplayUrls,
    workspace: &Path,
    has_token: bool,
    is_wildcard_bind: bool,
    fallback_from_port: Option<u16>,
) -> String {
    let auth_state = if has_token {
        "token aktif (wajib login untuk akses non-localhost)"
    } else if is_wildcard_bind {
        "tanpa token (akses LAN diblokir 403; tambah --token <rahasia> agar bisa diakses)"
    } else {
        "lokal saja (akses non-localhost diblokir 403)"
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "Selen Web UI native (v{version}, {embedded_count} aset SPA tertanam)"
    ));
    lines.push(format!("  Local     : {}", urls.local_url));
    if let Some(net) = &urls.network_url {
        lines.push(format!("  Network   : {net}"));
    }
    lines.push(format!("  Workspace : {}", workspace.display()));
    lines.push(format!("  Keamanan  : {auth_state}"));
    if let Some(orig) = fallback_from_port {
        lines.push(format!(
            "  Catatan   : port {orig} sedang dipakai, otomatis memakai URL di atas."
        ));
    }
    lines.join("\n")
}
