//! Lightweight Visual Preview & Screenshot Tool (`visual_preview`, v0.5.52).
//!
//! Merender berkas HTML lokal, URL web / dev-server localhost, atau slide `.pptx`/`.odp`/`.pdf`
//! menjadi berkas PNG di `.selencode/previews/` tanpa menambah crate berat — cukup memanfaatkan
//! utilitas host yang tersedia (`chromium`/`google-chrome`/`msedge`, atau `libreoffice` + `pdftoppm`).
//! Hasil PNG dapat langsung diperiksa Selena lewat `read_file` (multimodal vision) atau dikirim ke
//! pengguna lewat `send_file`.

use super::{run_timed, schema, str_arg, Ctx, Tool};
use crate::providers::ToolSpec;
use crate::security::{is_secret_file, resolve_in_sandbox};
use crate::tools::web::check_url_allowed;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 720;
const DEFAULT_MAX_PAGES: usize = 6;
const MAX_ALLOWED_PAGES: usize = 20;
const RENDER_TIMEOUT_SECS: u64 = 45;

/// Kemampuan renderer visual yang terdeteksi di mesin host.
#[derive(Debug, Clone)]
pub struct PreviewCapabilities {
    pub browser_bin: Option<PathBuf>,
    pub libreoffice_bin: Option<PathBuf>,
    pub pdftoppm_bin: Option<PathBuf>,
}

fn find_executable(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    for cand in candidates {
        let p = Path::new(cand);
        if p.is_absolute() && p.is_file() {
            return Some(p.to_path_buf());
        }
        for dir in &dirs {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
            #[cfg(windows)]
            {
                let full_exe = dir.join(format!("{cand}.exe"));
                if full_exe.is_file() {
                    return Some(full_exe);
                }
            }
        }
    }
    None
}

/// Deteksi biner headless browser (`chromium`/`chrome`/`msedge`), `libreoffice`, dan `pdftoppm`.
pub fn detect_preview_capabilities() -> PreviewCapabilities {
    let browser_candidates: &[&str] = &[
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "msedge",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ];
    let mut browser_bin = find_executable(browser_candidates);
    if browser_bin.is_none() {
        // Cek juga cache Chromium milik Playwright bila terpasang di host.
        if let Some(home) = std::env::var_os("HOME") {
            let pw_root = PathBuf::from(home).join(".cache").join("ms-playwright");
            if let Ok(entries) = std::fs::read_dir(pw_root) {
                for entry in entries.flatten() {
                    let p = entry.path().join("chrome-linux").join("chrome");
                    if p.is_file() {
                        browser_bin = Some(p);
                        break;
                    }
                    let p2 = entry.path().join("chrome-linux").join("headless_shell");
                    if p2.is_file() {
                        browser_bin = Some(p2);
                        break;
                    }
                }
            }
        }
    }

    let libreoffice_bin = find_executable(&[
        "libreoffice",
        "soffice",
        "/usr/bin/libreoffice",
        "/usr/bin/soffice",
        r"C:\Program Files\LibreOffice\program\soffice.exe",
    ]);
    let pdftoppm_bin = find_executable(&["pdftoppm", "/usr/bin/pdftoppm"]);

    PreviewCapabilities {
        browser_bin,
        libreoffice_bin,
        pdftoppm_bin,
    }
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ' || ch == '.') && !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 36 {
            break;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "preview".to_string()
    } else {
        trimmed
    }
}

fn is_localhost_url(url: &reqwest::Url) -> bool {
    matches!(
        url.host_str().map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

fn file_url_for_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// Tool `visual_preview`: tangkap pratinjau visual PNG dari URL, HTML, PPTX, atau PDF.
pub struct VisualPreview;

#[async_trait]
impl Tool for VisualPreview {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "visual_preview".into(),
            description: "Render URL/dev-server, berkas `.html`, atau slide `.pptx`/`.odp`/`.pdf` ke berkas PNG di `.selencode/previews/` untuk QA visual lewat `read_file`.".into(),
            parameters: schema(
                json!({
                    "target": {
                        "type": "string",
                        "description": "Path lokal workspace (`.html`, `.pptx`, `.odp`, `.pdf`) atau URL `http://`/`https://` (termasuk `http://127.0.0.1:PORT`)"
                    },
                    "width": { "type": "integer", "description": "Lebar viewport piksel untuk HTML/URL (default 1280)" },
                    "height": { "type": "integer", "description": "Tinggi viewport piksel untuk HTML/URL (default 720)" },
                    "max_pages": { "type": "integer", "description": "Maks halaman/slide PNG untuk PPTX/PDF (default 6, maks 20)" },
                    "name": { "type": "string", "description": "Prefix nama berkas keluaran opsional" }
                }),
                &["target"],
            ),
        }
    }

    fn needs_approval(&self, args: &Value) -> bool {
        str_arg(args, "target")
            .map(|t| {
                let low = t.trim().to_ascii_lowercase();
                low.starts_with("http://") || low.starts_with("https://")
            })
            .unwrap_or(false)
    }

    async fn run(&self, args: Value, ctx: &Ctx) -> Result<String> {
        let target_raw = str_arg(&args, "target")
            .ok_or_else(|| anyhow!("argumen 'target' wajib diisi"))?
            .trim()
            .to_string();
        if target_raw.is_empty() {
            return Err(anyhow!("argumen 'target' tidak boleh kosong"));
        }

        let width = args
            .get("width")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u32).clamp(320, 2560))
            .unwrap_or(DEFAULT_WIDTH);
        let height = args
            .get("height")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u32).clamp(240, 2160))
            .unwrap_or(DEFAULT_HEIGHT);
        let max_pages = args
            .get("max_pages")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, MAX_ALLOWED_PAGES))
            .unwrap_or(DEFAULT_MAX_PAGES);

        let caps = detect_preview_capabilities();
        let preview_dir = ctx.cwd.join(".selencode").join("previews");
        std::fs::create_dir_all(&preview_dir)?;

        let slug = str_arg(&args, "name")
            .map(sanitize_slug)
            .unwrap_or_else(|| sanitize_slug(&target_raw));
        let stamp = &uuid::Uuid::new_v4().simple().to_string()[..8];

        let lower = target_raw.to_ascii_lowercase();
        let is_url = lower.starts_with("http://") || lower.starts_with("https://");

        if is_url {
            let parsed = reqwest::Url::parse(&target_raw)
                .map_err(|e| anyhow!("URL tidak valid: {e}"))?;
            if !is_localhost_url(&parsed) {
                check_url_allowed(&target_raw).await?;
            }
            if !ctx
                .approver
                .ask(&format!("visual_preview: {target_raw}"), &format!("{width}x{height}"))
                .await
            {
                return Ok(format!("Ditolak user — screenshot '{target_raw}' dibatalkan."));
            }
            let Some(browser) = caps.browser_bin else {
                return Err(anyhow!(
                    "Headless browser (`chromium` / `google-chrome` / `msedge`) tidak ditemukan di host. Pasang Chromium atau Chrome agar `visual_preview` dapat mengambil screenshot URL."
                ));
            };
            let out_file = preview_dir.join(format!("{slug}_{stamp}.png"));
            render_with_browser(&browser, parsed.as_str(), &out_file, width, height).await?;
            return Ok(format_preview_report(&ctx.cwd, &[out_file], &target_raw));
        }

        // Berkas lokal di dalam sandbox workspace.
        let resolved = resolve_in_sandbox(&ctx.cwd, Path::new(&target_raw))?;
        if is_secret_file(&resolved) {
            return Err(anyhow!(
                "berkas rahasia tidak boleh dirender ke pratinjau visual: {}",
                resolved.display()
            ));
        }
        if !resolved.is_file() {
            return Err(anyhow!("berkas tidak ditemukan: {}", resolved.display()));
        }

        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        match ext.as_str() {
            "html" | "htm" | "svg" => {
                let Some(browser) = caps.browser_bin else {
                    return Err(anyhow!(
                        "Headless browser (`chromium` / `google-chrome` / `msedge`) tidak ditemukan di host untuk merender `{target_raw}`."
                    ));
                };
                let out_file = preview_dir.join(format!("{slug}_{stamp}.png"));
                let url = file_url_for_path(&resolved);
                render_with_browser(&browser, &url, &out_file, width, height).await?;
                Ok(format_preview_report(&ctx.cwd, &[out_file], &target_raw))
            }
            "pdf" => {
                let Some(pdftoppm) = caps.pdftoppm_bin else {
                    return Err(anyhow!(
                        "`pdftoppm` (poppler-utils) tidak ditemukan di host untuk merender PDF ke PNG."
                    ));
                };
                let pngs = render_pdf_to_pngs(&pdftoppm, &resolved, &preview_dir, &slug, stamp, max_pages).await?;
                Ok(format_preview_report(&ctx.cwd, &pngs, &target_raw))
            }
            "pptx" | "ppt" | "odp" | "docx" => {
                let Some(lo) = caps.libreoffice_bin else {
                    return Err(anyhow!(
                        "`libreoffice` / `soffice` tidak ditemukan di host untuk mengonversi `{target_raw}` ke PDF."
                    ));
                };
                let Some(pdftoppm) = caps.pdftoppm_bin else {
                    return Err(anyhow!(
                        "`pdftoppm` (poppler-utils) tidak ditemukan di host untuk merender slide PDF ke PNG."
                    ));
                };
                let tmp_pdf_dir = std::env::temp_dir().join(format!("selen_preview_{stamp}"));
                std::fs::create_dir_all(&tmp_pdf_dir)?;
                let mut cmd = Command::new(&lo);
                cmd.args(["--headless", "--convert-to", "pdf", "--outdir"])
                    .arg(&tmp_pdf_dir)
                    .arg(&resolved);
                let (rc, out) = run_timed(&mut cmd, RENDER_TIMEOUT_SECS).await?;
                if rc != Some(0) {
                    let _ = std::fs::remove_dir_all(&tmp_pdf_dir);
                    return Err(anyhow!("LibreOffice gagal mengonversi ke PDF (rc={rc:?}): {out}"));
                }
                let pdf_path = std::fs::read_dir(&tmp_pdf_dir)?
                    .flatten()
                    .map(|e| e.path())
                    .find(|p| p.extension().and_then(|e| e.to_str()).map(|s| s.eq_ignore_ascii_case("pdf")).unwrap_or(false))
                    .ok_or_else(|| anyhow!("LibreOffice tidak menghasilkan berkas PDF"))?;
                let pngs = render_pdf_to_pngs(&pdftoppm, &pdf_path, &preview_dir, &slug, stamp, max_pages).await;
                let _ = std::fs::remove_dir_all(&tmp_pdf_dir);
                let pngs = pngs?;
                Ok(format_preview_report(&ctx.cwd, &pngs, &target_raw))
            }
            other => Err(anyhow!(
                "ekstensi '.{other}' belum didukung oleh `visual_preview` (didukung: URL http/https, .html, .htm, .svg, .pdf, .pptx, .odp, .docx)"
            )),
        }
    }
}

async fn render_with_browser(
    browser: &Path,
    target_url: &str,
    out_png: &Path,
    width: u32,
    height: u32,
) -> Result<()> {
    let mut cmd = Command::new(browser);
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--no-sandbox",
        "--hide-scrollbars",
        &format!("--window-size={width},{height}"),
        &format!("--screenshot={}", out_png.display()),
        target_url,
    ]);
    let (rc, out) = run_timed(&mut cmd, RENDER_TIMEOUT_SECS).await?;
    if !out_png.is_file() || std::fs::metadata(out_png).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err(anyhow!(
            "headless browser gagal membuat PNG (rc={rc:?}): {}",
            out.chars().take(400).collect::<String>()
        ));
    }
    Ok(())
}

async fn render_pdf_to_pngs(
    pdftoppm: &Path,
    pdf_path: &Path,
    preview_dir: &Path,
    slug: &str,
    stamp: &str,
    max_pages: usize,
) -> Result<Vec<PathBuf>> {
    let prefix = preview_dir.join(format!("{slug}_{stamp}_p"));
    let mut cmd = Command::new(pdftoppm);
    cmd.args([
        "-png",
        "-r",
        "150",
        "-f",
        "1",
        "-l",
        &max_pages.to_string(),
    ])
    .arg(pdf_path)
    .arg(&prefix);
    let (rc, out) = run_timed(&mut cmd, RENDER_TIMEOUT_SECS).await?;
    if rc != Some(0) {
        return Err(anyhow!(
            "pdftoppm gagal merender PDF (rc={rc:?}): {}",
            out.chars().take(400).collect::<String>()
        ));
    }
    let expected_prefix = format!("{slug}_{stamp}_p");
    let mut files: Vec<PathBuf> = std::fs::read_dir(preview_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(&expected_prefix) && n.ends_with(".png"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(anyhow!("pdftoppm tidak menghasilkan berkas PNG"));
    }
    Ok(files)
}

fn format_preview_report(cwd: &Path, files: &[PathBuf], target: &str) -> String {
    let mut out = format!(
        "Visual preview berhasil dibuat untuk `{target}` ({} gambar):\n",
        files.len()
    );
    for f in files {
        let rel = f
            .strip_prefix(cwd)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| f.to_string_lossy().to_string());
        let kb = std::fs::metadata(f).map(|m| m.len() / 1024).unwrap_or(0);
        out.push_str(&format!("- `{rel}` ({kb} KB)\n"));
    }
    out.push_str(
        "Tip: panggil `read_file` pada path PNG di atas untuk inspeksi visual langsung (layout, teks terpotong, kontras), atau `send_file` untuk mengirimkannya ke pengguna.",
    );
    out
}
